//! Proxy pool state model — the operator half of `vm/proxy-pool.mjs`.
//!
//! [`crate::exit::ProxyPool`] already carries the binding half (bound-slot
//! encoding, `bind`/`unbind`/`allocateForVm`). This module adds what the
//! operator and the probe loop do to the rows:
//!
//! | Node (`vm/proxy-pool.mjs`) | here |
//! |---|---|
//! | `DEFAULT_CONFIG` :79, `load()` :837 (`{...DEFAULT_CONFIG, ...stored}`), `hydrateProxy` :332 | [`default_pool_config`], [`Pool::load`], [`hydrate_row`] |
//! | `isLocalForwarderHost` :138, `proxyScheme` :381, `socks5Record` :391, `parseSocks5Fields` :409, `parseSocks5Line` :431 | same names |
//! | `importLines` :1479, `importParsed` :1507, `ensureSocks` :1462, `findSocks` :1452 | [`Pool::import_lines`], [`Pool::import_parsed`], [`Pool::ensure_socks`] |
//! | `setEnabled` :1695, `remove` :1715, `update` :1738, `updateConfig` :1876, `_applyDnsDisableSvcbHttps` :1844 | same names |
//! | `_applyProbeResultInner` :2884, `_bootGraceActive` :2953, `bootStormShaped` :348, `probeAll` row filter :2686 | [`Pool::apply_probe_result`], [`Pool::boot_grace_active`], [`boot_storm_shaped`], [`Pool::probe_candidates`] |
//! | `startScheduler` :2964 (interval) | [`Pool::probe_interval_ms`] |
//!
//! **Invariant (design D5):** nothing in this module changes which slot is
//! bound to which row. Probe verdicts only touch `status` / `enabled` /
//! `consecutive_failures` / `last_error` / latency fields and report schedule
//! holds ([`Cascade`]); operator edits touch one row's own columns. Bindings
//! move only through [`crate::exit::ProxyPool::bind`] / `unbind` /
//! `allocate_for_vm`, which the slot side calls from the two allowed entries
//! (explicit rebind, first exit of an exit-less slot) — see
//! [`crate::exit_control`].

use crate::exit::{PoolConfig, ProxyPool, bound_vm_ids_of, clamp_bind_limit};
use crate::jscompat_local::json::{
    self as jsjson, JsObject, JsValue, js_string_to_number, js_trim,
};
use crate::jscompat_local::time::iso_from_ms;
use crate::kind::{str_or_empty, trimmed};
use crate::naming::is_local_egress_proxy;
use crate::socks::{ip_family, normalize_socks_host, socks_endpoint};

pub const PROXY_LABEL_MAX: usize = 64;
pub const GEMINI_BIND_LIMIT_DEFAULT: f64 = 1.0;
const PROBE_INTERVALS: [f64; 4] = [5.0, 10.0, 30.0, 60.0];

/// `DEFAULT_CONFIG` (key order as in Node, which is the order `save()` writes).
pub fn default_pool_config() -> JsObject {
    let mut o = JsObject::new();
    o.set("probe_interval_min", 10.0);
    o.set("probe_timeout_ms", 8000.0);
    o.set("max_failures", 2.0);
    o.set("boot_grace_min", 10.0);
    o.set("enabled", true);
    o.set("disconnect_on_error", false);
    o.set("geo_timeout_ms", 8000.0);
    o.set("follow_proxy_timezone", true);
    o.set("bind_limit", crate::exit::MAX_VMS_PER_PROXY);
    o.set("bind_limit_codex", 1.0);
    o.set("bind_limit_gemini", GEMINI_BIND_LIMIT_DEFAULT);
    o.set("dns_primary", "auto");
    o.set("dns_disable_svcb_https", false);
    o.set("ipv6_enabled", false);
    o
}

/// `Number(value)` on a JS value (`undefined` → NaN).
pub fn js_number(v: Option<&JsValue>) -> f64 {
    match v {
        None => f64::NAN,
        Some(JsValue::Null) => 0.0,
        Some(JsValue::Bool(b)) => f64::from(u8::from(*b)),
        Some(JsValue::Number(n)) => *n,
        Some(JsValue::String(s)) => js_string_to_number(s),
        Some(a @ JsValue::Array(_)) => js_string_to_number(&a.to_js_string()),
        Some(JsValue::Object(_)) => f64::NAN,
    }
}

fn is_nullish(v: Option<&JsValue>) -> bool {
    matches!(v, None | Some(JsValue::Null))
}

/// `a ?? b` over optional JS values.
fn coalesce<'a>(a: Option<&'a JsValue>, b: Option<&'a JsValue>) -> Option<&'a JsValue> {
    if is_nullish(a) { b } else { a }
}

fn is_integer(n: f64) -> bool {
    n.is_finite() && n.fract() == 0.0
}

// ---------------------------------------------------------------------------
// Parsing (import, edit)

/// `isLocalForwarderHost(value)`: loopback / RFC1918 / link-local / ULA host.
pub fn is_local_forwarder_host(value: &str) -> bool {
    let lower = js_trim(value).to_lowercase();
    let host = lower.strip_prefix('[').unwrap_or(&lower);
    let host = host.strip_suffix(']').unwrap_or(host);
    if host.is_empty() {
        return false;
    }
    if matches!(host, "localhost" | "::1" | "::" | "0.0.0.0") {
        return true;
    }
    let v4 = host.strip_prefix("::ffff:").unwrap_or(host);
    let parts: Vec<&str> = v4.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let a: u32 = parts[0].parse().unwrap_or(999);
        let b: u32 = parts[1].parse().unwrap_or(999);
        return a == 0
            || a == 127
            || a == 10
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 169 && b == 254);
    }
    let hb = host.as_bytes();
    let hexish = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    // /^f[cd][0-9a-f]{0,2}:/
    if hb.len() >= 3 && hb[0] == b'f' && (hb[1] == b'c' || hb[1] == b'd') {
        let rest = &hb[2..];
        let n = rest.iter().take(2).take_while(|b| hexish(**b)).count();
        if (0..=n).any(|k| rest.get(k) == Some(&b':')) {
            return true;
        }
    }
    // /^fe[89ab][0-9a-f]?:/
    if hb.len() >= 4 && hb[0] == b'f' && hb[1] == b'e' && matches!(hb[2], b'8' | b'9' | b'a' | b'b')
    {
        let rest = &hb[3..];
        if rest.first() == Some(&b':')
            || (rest.first().is_some_and(|b| hexish(*b)) && rest.get(1) == Some(&b':'))
        {
            return true;
        }
    }
    false
}

/// `proxyScheme(value)`: `socks5` (also `''`, `socks`, `socks5h`) or `http`; anything else `None`.
pub fn proxy_scheme(value: Option<&JsValue>) -> Option<&'static str> {
    let raw = match value {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => v.to_js_string(),
    };
    let mut s = js_trim(&raw).to_lowercase();
    // .replace(/:\/*$/, '')
    let trimmed_slashes = s.trim_end_matches('/').len();
    if s[..trimmed_slashes].ends_with(':') {
        s.truncate(trimmed_slashes - 1);
    }
    match s.as_str() {
        "" | "socks5" | "socks5h" | "socks" => Some("socks5"),
        "http" => Some("http"),
        _ => None,
    }
}

/// A validated proxy endpoint (`socks5Record` output).
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedProxy {
    pub scheme: &'static str,
    pub host: String,
    pub port: f64,
    pub username: Option<String>,
    pub password: Option<String>,
    pub raw: String,
}

impl ParsedProxy {
    /// `JSON.stringify([scheme || 'socks5', host, port, username || '', password || ''])` — the dedup key.
    pub fn key(&self) -> String {
        dedup_key(
            &JsValue::from(self.scheme),
            &JsValue::from(self.host.as_str()),
            &JsValue::from(self.port),
            &JsValue::from(self.username.clone()),
            &JsValue::from(self.password.clone()),
        )
    }

    pub fn to_js(&self) -> JsObject {
        let mut o = JsObject::new();
        o.set("scheme", self.scheme);
        o.set("host", self.host.as_str());
        o.set("port", self.port);
        o.set("username", JsValue::from(self.username.clone()));
        o.set("password", JsValue::from(self.password.clone()));
        o.set("raw", self.raw.as_str());
        o
    }
}

fn or_default(v: &JsValue, d: &str) -> JsValue {
    if v.truthy() {
        v.clone()
    } else {
        JsValue::from(d)
    }
}

fn dedup_key(
    scheme: &JsValue,
    host: &JsValue,
    port: &JsValue,
    user: &JsValue,
    pass: &JsValue,
) -> String {
    jsjson::stringify(&JsValue::Array(vec![
        or_default(scheme, "socks5"),
        host.clone(),
        port.clone(),
        or_default(user, ""),
        or_default(pass, ""),
    ]))
}

/// Dedup key of an existing row (`proxyKey` / `_findSocksRow` key).
pub fn row_dedup_key(row: &JsObject) -> String {
    let g = |k: &str| row.get(k).cloned().unwrap_or(JsValue::Null);
    dedup_key(
        &g("scheme"),
        &g("host"),
        &g("port"),
        &g("username"),
        &g("password"),
    )
}

fn is_socks_port(v: Option<&JsValue>) -> bool {
    let n = js_number(v);
    is_integer(n) && (1.0..=65535.0).contains(&n)
}

fn looks_like_host(v: &str) -> bool {
    let h = js_trim(v);
    !h.is_empty() && !h.bytes().all(|b| b.is_ascii_digit())
}

/// `socks5Record({ host, port, username, password, raw, scheme })`.
pub fn socks5_record(
    host: Option<&JsValue>,
    port: Option<&JsValue>,
    username: Option<&JsValue>,
    password: Option<&JsValue>,
    raw: Option<&JsValue>,
    scheme: Option<&JsValue>,
) -> Option<ParsedProxy> {
    // Destructuring defaults: `scheme = 'socks5'` applies to undefined only.
    let scheme = match scheme {
        None => Some("socks5"),
        Some(v) => proxy_scheme(Some(v)),
    }?;
    let host = normalize_socks_host(&str_or_empty(host));
    if !looks_like_host(&host) || !is_socks_port(port) {
        return None;
    }
    let user = match username {
        None | Some(JsValue::Null) => None,
        Some(JsValue::String(s)) if s.is_empty() => None,
        Some(v) => Some(v.to_js_string()),
    };
    let pass = match (&user, password) {
        (None, _) => None,
        (Some(_), None | Some(JsValue::Null)) => Some(String::new()),
        (Some(_), Some(v)) => Some(v.to_js_string()),
    };
    let port_n = js_number(port);
    let raw = match raw {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => socks_endpoint(&host, &JsValue::from(port_n)),
    };
    Some(ParsedProxy {
        scheme,
        host: js_trim(&host).to_string(),
        port: port_n,
        username: user,
        password: pass,
        raw,
    })
}

/// `parseSocks5Fields(fields)`: structured host / port / username / password import.
pub fn parse_socks5_fields(fields: &JsObject) -> Option<ParsedProxy> {
    socks5_record(
        fields.get("host"),
        fields.get("port"),
        coalesce(fields.get("username"), fields.get("user")),
        coalesce(fields.get("password"), fields.get("pass")),
        fields.get("raw"),
        coalesce(
            coalesce(fields.get("scheme"), fields.get("protocol")),
            fields.get("type"),
        ),
    )
}

/// `decodeURIComponent` (`None` = URIError).
pub fn decode_uri_component(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3)?;
            let v = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn strip_one_quote(raw: &str) -> &str {
    let s = raw.strip_prefix(['\'', '"']).unwrap_or(raw);
    s.strip_suffix(['\'', '"']).unwrap_or(s)
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// `/^[a-z][a-z0-9+.-]*:\/\//i`
fn has_scheme_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    if b.first().is_none_or(|c| !c.is_ascii_alphabetic()) {
        return false;
    }
    let mut i = 1;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'+' | b'.' | b'-')) {
        i += 1;
    }
    b[i..].starts_with(b"://")
}

fn is_js_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn sv(s: &str) -> JsValue {
    JsValue::from(s)
}

/// `parseSocks5Line(line, defaultScheme)`; `None` for comments, blanks and anything unparseable.
pub fn parse_socks5_line(line: &str, default_scheme: &str) -> Option<ParsedProxy> {
    let raw = js_trim(line);
    if raw.is_empty() || raw.starts_with('#') {
        return None;
    }
    let raw = js_trim(strip_one_quote(raw)).to_string();
    let ds = sv(default_scheme);
    if starts_with_ci(&raw, "socks5://") || starts_with_ci(&raw, "socks5h://") {
        let rewritten = if starts_with_ci(&raw, "socks5h://") {
            format!("socks5://{}", &raw["socks5h://".len()..])
        } else {
            raw.clone()
        };
        let u = url::Url::parse(&rewritten).ok()?;
        let port = match u.port() {
            Some(p) => JsValue::from(f64::from(p)),
            None => JsValue::from(1080.0),
        };
        let user = if u.username().is_empty() {
            JsValue::Null
        } else {
            JsValue::from(decode_uri_component(u.username())?)
        };
        let pass = match u.password() {
            Some(p) if !p.is_empty() => JsValue::from(decode_uri_component(p)?),
            _ => JsValue::Null,
        };
        return socks5_record(
            Some(&sv(u.host_str().unwrap_or(""))),
            Some(&port),
            Some(&user),
            Some(&pass),
            Some(&sv(&raw)),
            None,
        );
    }
    if starts_with_ci(&raw, "http://") {
        let u = url::Url::parse(&raw).ok()?;
        let path = u.path();
        if (!path.is_empty() && path != "/")
            || u.query().is_some_and(|q| !q.is_empty())
            || u.fragment().is_some_and(|f| !f.is_empty())
        {
            return None;
        }
        let port = match u.port() {
            Some(p) => JsValue::from(f64::from(p)),
            None => JsValue::from(80.0),
        };
        let user = if u.username().is_empty() {
            JsValue::Null
        } else {
            JsValue::from(decode_uri_component(u.username())?)
        };
        let pass = match u.password() {
            Some(p) if !p.is_empty() => JsValue::from(decode_uri_component(p)?),
            _ => JsValue::Null,
        };
        return socks5_record(
            Some(&sv(u.host_str().unwrap_or(""))),
            Some(&port),
            Some(&user),
            Some(&pass),
            Some(&sv(&raw)),
            Some(&sv("http")),
        );
    }
    if has_scheme_prefix(&raw) {
        return None;
    }
    if let Some(at) = raw.rfind('@').filter(|a| *a > 0) {
        let cred = &raw[..at];
        let host_port = &raw[at + 1..];
        // /^(\[[^\]]+\]|[^:]+):(\d+)$/
        let (host, port) = split_host_port(host_port)?;
        let (user, pass) = match cred.find(':') {
            Some(c) => (&cred[..c], &cred[c + 1..]),
            None => (cred, ""),
        };
        return socks5_record(
            Some(&sv(host)),
            Some(&sv(port)),
            Some(&sv(user)),
            Some(&sv(pass)),
            Some(&sv(&raw)),
            Some(&ds),
        );
    }
    if raw.contains('[') || raw.contains(']') {
        // /^\[([^\]]+)\]:(\d+)(?::([^:]*)(?::(.*))?)?$/
        let rest = raw.strip_prefix('[')?;
        let close = rest.find(']')?;
        let inner = &rest[..close];
        if inner.is_empty() || ip_family(inner) != 6 {
            return None;
        }
        let after = rest[close + 1..].strip_prefix(':')?;
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let port = &after[..digits];
        let tail = &after[digits..];
        let (user, pass) = if tail.is_empty() {
            (None, None)
        } else {
            let t = tail.strip_prefix(':')?;
            match t.find(':') {
                None => (Some(t), None),
                Some(c) => {
                    let p = &t[c + 1..];
                    if p.chars().any(is_js_line_terminator) {
                        return None;
                    }
                    (Some(&t[..c]), Some(p))
                }
            }
        };
        return socks5_record(
            Some(&sv(inner)),
            Some(&sv(port)),
            user.map(sv).as_ref(),
            pass.map(sv).as_ref(),
            Some(&sv(&raw)),
            Some(&ds),
        );
    }
    let before_last_colon = match raw.rfind(':') {
        Some(i) => &raw[..i],
        // slice(0, -1): everything but the last UTF-16 unit; a colon-less string is never IPv6.
        None => "",
    };
    if ip_family(&raw) == 6 || ip_family(before_last_colon) == 6 {
        return None;
    }
    let parts: Vec<&str> = raw.split(':').collect();
    let n = parts.len();
    let rec = |host: &str, port: &str, user: Option<&str>, pass: Option<&str>| {
        socks5_record(
            Some(&sv(host)),
            Some(&sv(port)),
            user.map(sv).as_ref(),
            pass.map(sv).as_ref(),
            Some(&sv(&raw)),
            Some(&ds),
        )
    };
    if n == 2 {
        return rec(parts[0], parts[1], None, None);
    }
    if n == 3 && looks_like_host(parts[0]) && is_socks_port(Some(&sv(parts[1]))) {
        return rec(parts[0], parts[1], Some(parts[2]), Some(""));
    }
    if n >= 4 && looks_like_host(parts[0]) && is_socks_port(Some(&sv(parts[1]))) {
        return rec(
            parts[0],
            parts[1],
            Some(parts[2]),
            Some(&parts[3..].join(":")),
        );
    }
    if n >= 4 && is_socks_port(Some(&sv(parts[n - 1]))) && looks_like_host(parts[n - 2]) {
        return rec(
            parts[n - 2],
            parts[n - 1],
            Some(parts[0]),
            Some(&parts[1..n - 2].join(":")),
        );
    }
    None
}

fn split_host_port(s: &str) -> Option<(&str, &str)> {
    let digits = s.bytes().rev().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let (head, port) = s.split_at(s.len() - digits);
    let host = head.strip_suffix(':')?;
    if host.starts_with('[') {
        // \[[^\]]+\] — exactly one bracket pair, non-empty inside.
        let inner = host.strip_prefix('[')?.strip_suffix(']')?;
        if inner.is_empty() || inner.contains(']') {
            return None;
        }
        return Some((host, port));
    }
    if host.is_empty() || host.contains(':') {
        return None;
    }
    Some((host, port))
}

/// `isRemoteSocksProbeRow(proxy)`: a SOCKS row on a public host (greeting-only probe).
pub fn is_remote_socks_probe_row(row: &JsObject) -> bool {
    let v = JsValue::Object(row.clone());
    if is_local_egress_proxy(Some(&v)) || row.get("scheme") == Some(&JsValue::from("http")) {
        return false;
    }
    let host = normalize_socks_host(&str_or_empty(row.get("host")));
    !host.is_empty() && !is_local_forwarder_host(&host)
}

/// `bootStormShaped(error)`: `/^(?:[a-z_]+_)?timeout(?:：|$)/`.
pub fn boot_storm_shaped(error: &str) -> bool {
    let b = error.as_bytes();
    let run = b
        .iter()
        .take_while(|c| c.is_ascii_lowercase() || **c == b'_')
        .count();
    // Prefix length k: 0, or ≥ 2 characters of [a-z_] ending in '_'.
    (0..=run).any(|k| {
        (k == 0 || (k >= 2 && b[k - 1] == b'_'))
            && error[k..].starts_with("timeout")
            && (k + 7 == b.len() || error[k + 7..].starts_with('：'))
    })
}

/// `normalizeLatencyValue(value)`.
pub fn normalize_latency_value(v: Option<&JsValue>) -> JsValue {
    match v {
        None | Some(JsValue::Null) => JsValue::Null,
        Some(JsValue::String(s)) if s.is_empty() => JsValue::Null,
        Some(x) => {
            let n = js_number(Some(x));
            if !n.is_finite() || n < 0.0 {
                JsValue::Null
            } else {
                JsValue::from(js_round(n).min(86_400_000.0))
            }
        }
    }
}

/// `Math.round` (ties toward +∞).
fn js_round(n: f64) -> f64 {
    (n + 0.5).floor()
}

const LATENCY_ERROR_CODES: [&str; 12] = [
    "invalid_target",
    "proxy_unavailable",
    "timeout",
    "proxy_connect_failed",
    "proxy_auth_failed",
    "proxy_tunnel_failed",
    "dns_error",
    "tls_error",
    "http_status",
    "response_too_large",
    "network_error",
    "unknown_error",
];

/// `sanitizeLatencyError(value)` (`vm/proxy-latency.mjs:51`).
pub fn sanitize_latency_error(v: Option<&JsValue>) -> JsValue {
    match v {
        None | Some(JsValue::Null) => JsValue::Null,
        Some(JsValue::String(s)) if s.is_empty() => JsValue::Null,
        Some(x) => {
            let code = x.to_js_string();
            if LATENCY_ERROR_CODES.contains(&code.as_str()) {
                JsValue::from(code)
            } else {
                JsValue::from("unknown_error")
            }
        }
    }
}

/// `hydrateProxy(row)` on load: normalised host, `bound_vm_ids` array + first id.
pub fn hydrate_row(row: &JsObject) -> JsObject {
    let mut out = row.clone();
    let ids = bound_vm_ids_of(row);
    let host = normalize_socks_host(&str_or_empty(row.get("host")));
    if !host.is_empty() {
        out.set("host", host);
    }
    out.set(
        "bound_vm_ids",
        JsValue::Array(ids.iter().map(|s| JsValue::from(s.as_str())).collect()),
    );
    out.set("bound_vm_id", JsValue::from(ids.first().cloned()));
    out.set(
        "retired_for",
        match crate::exit::parse_retired_for_js(row.get("retired_for")) {
            Some(list) => JsValue::Array(list),
            None => JsValue::Null,
        },
    );
    out
}

/// `normalizeOwnerId(id)`.
pub fn normalize_owner_id(v: Option<&JsValue>) -> JsValue {
    let s = trimmed(v);
    if s.is_empty() {
        JsValue::Null
    } else {
        JsValue::from(s)
    }
}

// ---------------------------------------------------------------------------
// Probe verdicts

/// `result.scope` of a probe (`probeOne` / `_probeRow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeScope {
    Policy,
    Pending,
    Local,
    Node,
    Socks,
    Egress,
    Skipped,
}

impl ProbeScope {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "policy" => Self::Policy,
            "pending" => Self::Pending,
            "local" => Self::Local,
            "node" => Self::Node,
            "socks" => Self::Socks,
            "egress" => Self::Egress,
            "skipped" => Self::Skipped,
            _ => return None,
        })
    }
}

/// One probe outcome as `_applyProbeResultInner` reads it. Latency fields stay
/// JS values so the row gets exactly what Node would store.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeResult {
    pub ok: bool,
    pub scope: ProbeScope,
    pub error: Option<String>,
    pub latency_ms: JsValue,
    pub latency_kind: JsValue,
    pub latency_target: JsValue,
    pub latency_error: JsValue,
    pub endpoint_latency_ms: JsValue,
}

impl ProbeResult {
    pub fn ok(scope: ProbeScope) -> Self {
        Self {
            ok: true,
            scope,
            error: None,
            latency_ms: JsValue::Null,
            latency_kind: JsValue::Null,
            latency_target: JsValue::Null,
            latency_error: JsValue::Null,
            endpoint_latency_ms: JsValue::Null,
        }
    }

    pub fn fail(scope: ProbeScope, error: &str) -> Self {
        Self {
            ok: false,
            error: Some(error.to_string()),
            ..Self::ok(scope)
        }
    }

    /// From the JSON shape `probeOne` returns.
    pub fn from_js(v: &JsValue) -> Option<Self> {
        let scope = ProbeScope::parse(&str_or_empty(v.get("scope")))?;
        let f = |k: &str| v.get(k).cloned().unwrap_or(JsValue::Null);
        Some(Self {
            ok: v.get("ok").is_some_and(JsValue::truthy),
            scope,
            error: v
                .get("error")
                .filter(|e| e.truthy())
                .map(JsValue::to_js_string),
            latency_ms: f("latency_ms"),
            latency_kind: f("latency_kind"),
            latency_target: f("latency_target"),
            latency_error: f("latency_error"),
            endpoint_latency_ms: f("endpoint_latency_ms"),
        })
    }
}

/// Schedule-hold side effects of a verdict (`onDisableVm` / `onEnableVm` →
/// `reconcileProxyScheduleHold`). They put or lift a `proxy_cooldown` hold;
/// they never touch `vm.proxy`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cascade {
    Disable {
        vm_id: String,
        reason: String,
        proxy_id: String,
    },
    Enable {
        vm_id: String,
        reason: String,
        proxy_id: String,
    },
}

/// Options of `_applyProbeResultInner`.
#[derive(Clone, Debug, Default)]
pub struct ApplyOpts {
    /// `cascade` (default true; runtime failures pass false).
    pub no_cascade: bool,
    /// `vmIds`: the site this verdict belongs to; `None` = every bound slot.
    pub vm_ids: Option<Vec<String>>,
}

/// `usesHostEgress(vmId, proxyId)`.
pub type UsesHostEgress = Box<dyn Fn(&str, &str) -> bool + Send + Sync>;

// ---------------------------------------------------------------------------
// The pool

/// Result of `importParsed`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportResult {
    /// New rows, in insertion order.
    pub added: Vec<JsObject>,
    /// Every skipped record (`skip_details` is the first 20).
    pub skipped: Vec<JsObject>,
    /// Ids of the rows the duplicate records matched (by the dedup key, credentials included).
    pub matched_ids: Vec<String>,
    /// Rows this import put on the `degraded_pool_ids` list (`extra.degradedPool`).
    pub degraded_pool_added: usize,
}

impl ImportResult {
    pub fn skip_details(&self) -> &[JsObject] {
        &self.skipped[..self.skipped.len().min(20)]
    }
}

/// One record handed to [`Pool::import_parsed`].
#[derive(Clone, Debug, PartialEq)]
pub enum ImportRecord {
    Parsed(ParsedProxy),
    /// `{ __invalid: label }`.
    Invalid(String),
}

/// Result of [`Pool::update`].
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateOutcome {
    pub row: JsObject,
    /// Host/port/scheme/credentials changed: every bound slot's exit changed with it.
    pub connection_changed: bool,
    pub domain_forward_changed: bool,
    pub dns_disable_svcb_https_changed: bool,
}

/// Errors of the operator operations (Node's `{ ok: false, error }` codes).
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum PoolError {
    #[error("{code}")]
    Invalid {
        code: String,
        detail: Option<JsObject>,
    },
}

impl PoolError {
    fn code(code: &str) -> Self {
        Self::Invalid {
            code: code.to_string(),
            detail: None,
        }
    }

    pub fn code_str(&self) -> &str {
        match self {
            Self::Invalid { code, .. } => code,
        }
    }
}

/// The working set of `ProxyPool`: rows with their binding semantics
/// ([`ProxyPool`]) plus the full `proxy_pool_config`.
pub struct Pool {
    pub pool: ProxyPool,
    pub config: JsObject,
    /// `_bootAt` — the process start the boot grace is measured from.
    pub boot_at_ms: i64,
    /// `uid('px')` (`px-` + 8 hex).
    pub new_id: Box<dyn FnMut() -> String + Send + Sync>,
    pub uses_host_egress: UsesHostEgress,
    /// Row identity per id ([`Pool::row_identity`]); assigned on first use. Public only so a
    /// struct literal can start it empty (`Default::default()`); never edit it directly.
    pub identities: std::collections::HashMap<String, u64>,
}

/// Process-wide source of row identities (a reload never reuses one).
static NEXT_ROW_IDENTITY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_row_identity() -> u64 {
    NEXT_ROW_IDENTITY.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn default_new_id() -> String {
    let hex = crate::util::random_hex(4).unwrap_or_else(|_| {
        use crate::util::Clock as _;
        format!("{:08x}", crate::util::SystemClock.now_ms() as u32)
    });
    format!("px-{hex}")
}

impl Pool {
    /// `load()`: `{ ...DEFAULT_CONFIG, ...stored }` and hydrated rows.
    pub fn load(rows: &[JsObject], stored_config: Option<&JsObject>, boot_at_ms: i64) -> Self {
        let mut config = default_pool_config();
        if let Some(c) = stored_config {
            config.assign(c);
        }
        let rows: Vec<JsObject> = rows.iter().map(hydrate_row).collect();
        Self {
            pool: ProxyPool::new(rows, pool_config_of(&config)),
            config,
            boot_at_ms,
            new_id: Box::new(default_new_id),
            uses_host_egress: Box::new(|_, _| true),
            identities: std::collections::HashMap::new(),
        }
    }

    pub fn rows(&self) -> &[JsObject] {
        &self.pool.rows
    }

    /// Identity of the row `id` as Node's probe sees it (`this.state.proxies.includes(proxy)`):
    /// Node replaces the row *object* on `setEnabled`, on a connection `update` and on `load`, and
    /// drops it on `remove`; a probe result from before such an operator action must not undo it.
    /// The probe loop captures this before its network I/O and drops its verdict when it changed
    /// (vm2-proxyprobe `stillCurrent`). `None` = no such row. A reload ([`Pool::load`]) starts a
    /// fresh map, and identities are never reused within the process.
    pub fn row_identity(&mut self, id: &str) -> Option<u64> {
        self.index_of(id)?;
        Some(
            *self
                .identities
                .entry(id.to_string())
                .or_insert_with(next_row_identity),
        )
    }

    /// The row object was replaced (Node: `{ ...p }` / `updated`).
    fn replace_identity(&mut self, id: &str) {
        self.identities.insert(id.to_string(), next_row_identity());
    }

    fn sync_config(&mut self) {
        self.pool.config = pool_config_of(&self.config);
    }

    fn now(&self) -> i64 {
        (self.pool.now_ms)()
    }

    fn ipv6_enabled(&self) -> bool {
        self.config.get("ipv6_enabled") == Some(&JsValue::Bool(true))
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.pool
            .rows
            .iter()
            .position(|r| r.get("id") == Some(&JsValue::from(id)))
    }

    /// `startScheduler` interval: `probe_interval_min || 10` minutes; `None` when probing is off.
    pub fn probe_interval_ms(&self) -> Option<i64> {
        if !self.config.get("enabled").is_some_and(JsValue::truthy) {
            return None;
        }
        let m = self
            .config
            .get("probe_interval_min")
            .filter(|v| v.truthy())
            .map(|v| js_number(Some(v)))
            .unwrap_or(10.0);
        Some((m * 60_000.0) as i64)
    }

    // -- import ------------------------------------------------------------

    /// `importLines(text, extra)`. `extra` is the route's object (`defaultScheme`,
    /// `fields`/`proxies`/`entries`, `host`, `port`, `username`, `password`, `ownerUserId`,
    /// `degradedPool`: put the new and the matched rows on the `degraded_pool_ids` list).
    pub fn import_lines(&mut self, text: &str, extra: &JsObject) -> ImportResult {
        // proxyScheme(undefined) is 'socks5'; an invalid value falls back to SOCKS5.
        let default_scheme = proxy_scheme(extra.get("defaultScheme")).unwrap_or("socks5");
        let mut parsed: Vec<ImportRecord> = Vec::new();
        for line in split_lines(text) {
            if js_trim(line).is_empty() {
                continue;
            }
            parsed.push(match parse_socks5_line(line, default_scheme) {
                Some(p) => ImportRecord::Parsed(p),
                None => ImportRecord::Invalid(js_trim(line).to_string()),
            });
        }
        let fields = [
            extra.get("fields"),
            extra.get("proxies"),
            extra.get("entries"),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .cloned()
        .unwrap_or(JsValue::Array(Vec::new()));
        let items: Vec<JsValue> = match fields {
            JsValue::Array(a) => a,
            other => vec![other],
        };
        for item in &items {
            if !item.truthy() {
                continue;
            }
            match item {
                JsValue::Object(o) => {
                    let mut f = o.clone();
                    let scheme = coalesce(
                        coalesce(coalesce(o.get("scheme"), o.get("protocol")), o.get("type")),
                        None,
                    )
                    .cloned()
                    .unwrap_or_else(|| JsValue::from(default_scheme));
                    f.set("scheme", scheme);
                    parsed.push(match parse_socks5_fields(&f) {
                        Some(p) => ImportRecord::Parsed(p),
                        None => ImportRecord::Invalid(format!(
                            "{}:{}",
                            str_or_empty(o.get("host")),
                            str_or_empty(o.get("port"))
                        )),
                    });
                }
                // Arrays are objects to `typeof`, and have no host/port.
                JsValue::Array(_) => parsed.push(ImportRecord::Invalid(":".into())),
                _ => {}
            }
        }
        if extra.get("host").is_some_and(JsValue::truthy)
            || extra.get("port").is_some_and(JsValue::truthy)
        {
            let mut f = extra.clone();
            let scheme = coalesce(extra.get("scheme"), None)
                .cloned()
                .unwrap_or_else(|| JsValue::from(default_scheme));
            f.set("scheme", scheme);
            parsed.push(match parse_socks5_fields(&f) {
                Some(p) => ImportRecord::Parsed(p),
                None => ImportRecord::Invalid(format!(
                    "{}:{}",
                    str_or_empty(extra.get("host")),
                    str_or_empty(extra.get("port"))
                )),
            });
        }
        let owner = match extra.get("ownerUserId").filter(|v| v.truthy()) {
            Some(v) => Some(v.clone()),
            None => extra.get("owner_user_id").cloned(),
        };
        let mut out = self.import_parsed(&parsed, owner.as_ref());
        if extra.get("degradedPool") == Some(&JsValue::Bool(true)) {
            let mut ids: Vec<String> = out
                .added
                .iter()
                .map(|r| str_or_empty(r.get("id")))
                .collect();
            ids.extend(out.matched_ids.iter().cloned());
            out.degraded_pool_added = self.add_degraded_pool_ids(&ids);
        }
        out
    }

    /// Put non-local rows on the `degraded_pool_ids` list; returns how many were not on it yet.
    fn add_degraded_pool_ids(&mut self, ids: &[String]) -> usize {
        let mut list = degraded_pool_ids_of(&self.config);
        let before = list.len();
        for id in ids {
            let remote = self
                .pool
                .row(id)
                .is_some_and(|r| !is_local_egress_proxy(Some(&JsValue::Object(r.clone()))));
            if remote && !list.contains(id) {
                list.push(id.clone());
            }
        }
        let added = list.len() - before;
        if added > 0 {
            self.set_degraded_pool_ids(list);
            self.sync_config();
        }
        added
    }

    /// Whether a degraded slot may be switched to `id` under the list as it is now.
    pub fn allows_degraded_switch(&self, id: &str) -> bool {
        let list = degraded_pool_ids_of(&self.config);
        list.is_empty() || list.iter().any(|x| x == id)
    }

    fn set_degraded_pool_ids(&mut self, ids: Vec<String>) {
        self.config.set(
            "degraded_pool_ids",
            JsValue::Array(ids.into_iter().map(JsValue::from).collect()),
        );
    }

    /// The list after `patch`, `None` when the patch leaves it alone. `degraded_pool_ids`
    /// replaces it; `degraded_pool_remove`, then `degraded_pool_add`, edit the list as it is
    /// now, so two administrators keep each other's changes.
    fn patched_degraded_pool(&self, patch: &JsObject) -> Result<Option<Vec<String>>, PoolError> {
        let get = |key: &str| patch.get(key).filter(|v| !is_nullish(Some(v)));
        let replace = get("degraded_pool_ids");
        let remove = get("degraded_pool_remove");
        let add = get("degraded_pool_add");
        if replace.is_none() && remove.is_none() && add.is_none() {
            return Ok(None);
        }
        let mut ids = match replace {
            Some(v) => self.parse_degraded_pool_ids(v)?,
            None => degraded_pool_ids_of(&self.config),
        };
        if let Some(v) = remove {
            let gone = parse_id_list(v)?;
            ids.retain(|id| !gone.contains(id));
        }
        if let Some(v) = add {
            for id in self.parse_degraded_pool_ids(v)? {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        Ok(Some(ids))
    }

    /// Ids to put on the list: trimmed, without blanks and repeats. A new id must name a
    /// non-local row; an id already on the list stays valid after its row was deleted.
    fn parse_degraded_pool_ids(&self, value: &JsValue) -> Result<Vec<String>, PoolError> {
        let current = degraded_pool_ids_of(&self.config);
        let ids = parse_id_list(value)?;
        for id in ids.iter().filter(|id| !current.contains(id)) {
            let code = match self.pool.row(id) {
                None => "degraded_pool_proxy_not_found",
                Some(r) if is_local_egress_proxy(Some(&JsValue::Object(r.clone()))) => {
                    "degraded_pool_local_unsupported"
                }
                Some(_) => continue,
            };
            let mut detail = JsObject::new();
            detail.set("proxy_id", id.as_str());
            return Err(PoolError::Invalid {
                code: code.into(),
                detail: Some(detail),
            });
        }
        Ok(ids)
    }

    /// `importParsed(records, { ownerUserId })`. New rows only; existing rows and
    /// every binding are untouched.
    pub fn import_parsed(
        &mut self,
        records: &[ImportRecord],
        owner: Option<&JsValue>,
    ) -> ImportResult {
        let mut out = ImportResult::default();
        // Dedup key -> id of the first row that has it.
        let mut existing: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for r in &self.pool.rows {
            existing
                .entry(row_dedup_key(r))
                .or_insert_with(|| str_or_empty(r.get("id")));
        }
        let svcb = self.config.get("dns_disable_svcb_https") == Some(&JsValue::Bool(true));
        for rec in records {
            let parsed = match rec {
                ImportRecord::Invalid(label) => {
                    if !label.is_empty() {
                        let mut s = JsObject::new();
                        s.set("line", label.as_str());
                        s.set("reason", "parse_failed");
                        s.set(
                            "message",
                            "Invalid proxy endpoint; use socks5://, http:// or host:port (IPv6 requires [host]:port or socks5h://[host]:port)",
                        );
                        out.skipped.push(s);
                    }
                    continue;
                }
                ImportRecord::Parsed(p) => p,
            };
            if parsed.host.is_empty() || parsed.port == 0.0 || parsed.port.is_nan() {
                continue;
            }
            let key = parsed.key();
            if let Some(id) = existing.get(&key) {
                out.matched_ids.push(id.clone());
                let mut s = JsObject::new();
                s.set(
                    "line",
                    socks_endpoint(&parsed.host, &JsValue::from(parsed.port)),
                );
                s.set("reason", "duplicate");
                out.skipped.push(s);
                continue;
            }
            let id = (self.new_id)();
            existing.insert(key, id.clone());
            let mut row = JsObject::new();
            row.set("id", id);
            row.set("scheme", parsed.scheme);
            row.set("host", parsed.host.as_str());
            row.set("port", parsed.port);
            row.set("username", JsValue::from(parsed.username.clone()));
            row.set("password", JsValue::from(parsed.password.clone()));
            row.set("raw", parsed.raw.as_str());
            row.set("status", "unknown");
            row.set("enabled", true);
            row.set("owner_user_id", normalize_owner_id(owner));
            row.set("bound_vm_id", JsValue::Null);
            row.set("bound_vm_ids", JsValue::Array(Vec::new()));
            row.set("consecutive_failures", 0.0);
            row.set("latency_ms", JsValue::Null);
            row.set("last_probe_at", JsValue::Null);
            row.set("last_error", JsValue::Null);
            row.set("created_at", iso_from_ms(self.now()));
            row.set("dns_disable_svcb_https", svcb);
            self.pool.rows.push(row.clone());
            out.added.push(row);
        }
        out
    }

    /// `ensureSocks(fields, { ownerUserId, label })`: the row with these
    /// credentials, created when absent (same credentials never get a second id).
    pub fn ensure_socks(
        &mut self,
        fields: &JsObject,
        owner: Option<&JsValue>,
        label: Option<&str>,
    ) -> Result<(bool, JsObject), PoolError> {
        let parsed = parse_socks5_fields(fields).ok_or_else(|| PoolError::code("invalid_proxy"))?;
        let key = parsed.key();
        if let Some(found) = self.pool.rows.iter().find(|r| row_dedup_key(r) == key) {
            return Ok((false, found.clone()));
        }
        let imported = self.import_parsed(&[ImportRecord::Parsed(parsed)], owner);
        let id = imported
            .added
            .first()
            .and_then(|r| r.get("id"))
            .map(JsValue::to_js_string)
            .ok_or_else(|| PoolError::code("proxy_import_failed"))?;
        let idx = self
            .index_of(&id)
            .ok_or_else(|| PoolError::code("proxy_import_failed"))?;
        let name = utf16_prefix(js_trim(label.unwrap_or("")), 80);
        if !name.is_empty() {
            self.pool.rows[idx].set("label", name);
        }
        Ok((true, self.pool.rows[idx].clone()))
    }

    // -- operator edits ----------------------------------------------------

    /// Manual disable has no probe error. The controller applies holds from the slot records.
    pub fn set_enabled(&mut self, proxy_id: &str, on: bool) -> Result<JsObject, PoolError> {
        let idx = self
            .index_of(proxy_id)
            .ok_or_else(|| PoolError::code("proxy_not_found"))?;
        self.replace_identity(proxy_id);
        let row = &mut self.pool.rows[idx];
        row.set("enabled", on);
        row.set("last_error", JsValue::Null);
        if on {
            row.set("status", "unknown");
            row.set("consecutive_failures", 0.0);
        } else {
            row.set("status", "dead");
        }
        Ok(row.clone())
    }

    /// `remove(proxyId)`: the row goes; the slots that listed it keep their
    /// `vm.proxy` (Rust: they now boot to `proxy_unavailable`, see `exit_control`).
    pub fn remove(&mut self, proxy_id: &str) -> Result<JsObject, PoolError> {
        let idx = self
            .index_of(proxy_id)
            .ok_or_else(|| PoolError::code("proxy_not_found"))?;
        self.identities.remove(proxy_id);
        Ok(self.pool.rows.remove(idx))
    }

    /// `update(proxyId, patch)` — `PUT /proxies/:id`. Only keys present in
    /// `patch` are touched; a connection change keeps the id (and the bindings)
    /// but changes where every bound slot leaves from.
    pub fn update(&mut self, proxy_id: &str, patch: &JsObject) -> Result<UpdateOutcome, PoolError> {
        let idx = self
            .index_of(proxy_id)
            .ok_or_else(|| PoolError::code("proxy_not_found"))?;
        let p = self.pool.rows[idx].clone();
        let has = |k: &str| patch.contains_key(k);
        let connection = ["scheme", "host", "port", "username", "password"]
            .iter()
            .any(|k| has(k));
        if !connection && !has("label") && !has("domain_forward") && !has("dns_disable_svcb_https")
        {
            return Err(PoolError::code("no_editable_fields"));
        }
        let local = is_local_egress_proxy(Some(&JsValue::Object(p.clone())));
        let mut label = match p.get("label").filter(|v| v.truthy()) {
            Some(v) => v.clone(),
            None => JsValue::Null,
        };
        if has("label") {
            let v = patch.get("label");
            if !is_nullish(v) && !matches!(v, Some(JsValue::String(_))) {
                return Err(PoolError::code("invalid_label"));
            }
            let s = js_trim(&str_or_empty(v)).to_string();
            if utf16_len(&s) > PROXY_LABEL_MAX {
                let mut d = JsObject::new();
                d.set("max", PROXY_LABEL_MAX as f64);
                return Err(PoolError::Invalid {
                    code: "label_too_long".into(),
                    detail: Some(d),
                });
            }
            label = if s.is_empty() {
                JsValue::Null
            } else {
                JsValue::from(s)
            };
        }
        let old_df = p.get("domain_forward").is_some_and(JsValue::truthy);
        let mut domain_forward = old_df;
        if has("domain_forward") {
            let v = patch.get("domain_forward");
            let Some(JsValue::Bool(b)) = v else {
                return Err(PoolError::code("invalid_domain_forward"));
            };
            if *b && local {
                return Err(PoolError::code("domain_forward_unsupported"));
            }
            domain_forward = *b;
        }
        let old_dns = p.get("dns_disable_svcb_https").is_some_and(JsValue::truthy);
        let mut dns = old_dns;
        if has("dns_disable_svcb_https") {
            let Some(JsValue::Bool(b)) = patch.get("dns_disable_svcb_https") else {
                return Err(PoolError::code("invalid_dns_disable_svcb_https"));
            };
            if *b && local {
                return Err(PoolError::code("dns_disable_svcb_https_unsupported"));
            }
            dns = *b;
        }
        if !connection {
            let row = &mut self.pool.rows[idx];
            row.set("label", label);
            row.set("domain_forward", domain_forward);
            row.set("dns_disable_svcb_https", dns);
            return Ok(UpdateOutcome {
                row: row.clone(),
                connection_changed: false,
                domain_forward_changed: domain_forward != old_df,
                dns_disable_svcb_https_changed: dns != old_dns,
            });
        }
        let mut scheme = JsValue::from(match p.get("scheme").filter(|v| v.truthy()) {
            Some(v) => v.to_js_string(),
            None => "socks5".into(),
        });
        if has("scheme") {
            if local {
                return Err(PoolError::code("scheme_unsupported"));
            }
            scheme = JsValue::from(
                proxy_scheme(patch.get("scheme"))
                    .ok_or_else(|| PoolError::code("invalid_scheme"))?,
            );
        }
        let username = if has("username") {
            patch.get("username")
        } else {
            p.get("username")
        };
        let username_empty = matches!(username, None | Some(JsValue::Null))
            || matches!(username, Some(JsValue::String(s)) if s.is_empty());
        if has("password") && patch.get("password") != Some(&JsValue::from("")) && username_empty {
            return Err(PoolError::code("password_without_username"));
        }
        let password = if has("password") {
            patch.get("password").cloned()
        } else if username.is_some_and(JsValue::truthy) {
            p.get("password").cloned()
        } else {
            Some(JsValue::Null)
        };
        let next = socks5_record(
            if has("host") {
                patch.get("host")
            } else {
                p.get("host")
            },
            if has("port") {
                patch.get("port")
            } else {
                p.get("port")
            },
            username,
            password.as_ref(),
            None,
            Some(&scheme),
        )
        .ok_or_else(|| PoolError::code("invalid_proxy"))?;
        let mut updated = p.clone();
        updated.set("scheme", next.scheme);
        updated.set("host", next.host.as_str());
        updated.set("port", next.port);
        updated.set("username", JsValue::from(next.username.clone()));
        updated.set("password", JsValue::from(next.password.clone()));
        updated.set("raw", socks_endpoint(&next.host, &JsValue::from(next.port)));
        updated.set("label", label);
        updated.set("domain_forward", domain_forward);
        updated.set("dns_disable_svcb_https", dns);
        self.pool.rows[idx] = updated.clone();
        self.replace_identity(proxy_id);
        Ok(UpdateOutcome {
            row: updated,
            connection_changed: true,
            domain_forward_changed: domain_forward != old_df,
            dns_disable_svcb_https_changed: dns != old_dns,
        })
    }

    /// `_applyDnsDisableSvcbHttps(value)`: the flipped ids and the eligible count.
    pub fn apply_dns_disable_svcb_https(&mut self, value: bool) -> (Vec<String>, usize) {
        let mut changed = Vec::new();
        let mut eligible = 0;
        for p in &mut self.pool.rows {
            if is_local_egress_proxy(Some(&JsValue::Object(p.clone()))) {
                continue;
            }
            eligible += 1;
            if p.get("dns_disable_svcb_https").is_some_and(JsValue::truthy) == value {
                continue;
            }
            p.set("dns_disable_svcb_https", value);
            changed.push(str_or_empty(p.get("id")));
        }
        self.config.set("dns_disable_svcb_https", value);
        (changed, eligible)
    }

    /// `updateConfig(patch)`. Returns the ids whose SVCB switch flipped. Like Node,
    /// a validation error after an earlier key was applied leaves that key applied.
    pub fn update_config(&mut self, patch: &JsObject) -> Result<Vec<String>, PoolError> {
        let present = |k: &str| !is_nullish(patch.get(k));
        let with_range = |code: &str, min: f64, max: f64| {
            let mut d = JsObject::new();
            d.set("min", min);
            d.set("max", max);
            PoolError::Invalid {
                code: code.into(),
                detail: Some(d),
            }
        };
        if patch.contains_key("dns_disable_svcb_https")
            && !matches!(patch.get("dns_disable_svcb_https"), Some(JsValue::Bool(_)))
        {
            return Err(PoolError::code("invalid_dns_disable_svcb_https"));
        }
        if present("ipv6_enabled") && !matches!(patch.get("ipv6_enabled"), Some(JsValue::Bool(_))) {
            return Err(PoolError::code("invalid_ipv6_enabled"));
        }
        if present("bind_limit_codex")
            && parse_bind_limit_codex(patch.get("bind_limit_codex")).is_none()
        {
            return Err(with_range("invalid_bind_limit_codex", 0.0, 32.0));
        }
        if present("bind_limit_gemini") {
            let n = js_number(patch.get("bind_limit_gemini"));
            if !is_integer(n) || !(1.0..=32.0).contains(&n) {
                return Err(with_range("invalid_bind_limit_gemini", 1.0, 32.0));
            }
        }
        let degraded_pool = self.patched_degraded_pool(patch)?;
        if present("dns_primary") {
            let v = patch.get("dns_primary").cloned().unwrap_or(JsValue::Null);
            if !crate::egress::config::valid_dns_primary(&v) {
                return Err(PoolError::code("invalid_dns_primary"));
            }
            self.config.set("dns_primary", v);
        }
        let mut changed = Vec::new();
        if let Some(JsValue::Bool(b)) = patch.get("dns_disable_svcb_https") {
            changed = self.apply_dns_disable_svcb_https(*b).0;
        }
        if present("probe_interval_min") {
            let n = js_number(patch.get("probe_interval_min"));
            if !PROBE_INTERVALS.contains(&n) {
                return Err(PoolError::code("invalid_interval"));
            }
            self.config.set("probe_interval_min", n);
        }
        if present("probe_timeout_ms") {
            self.config.set(
                "probe_timeout_ms",
                js_max(
                    1000.0,
                    or_number(js_number(patch.get("probe_timeout_ms")), 8000.0),
                ),
            );
        }
        if present("geo_timeout_ms") {
            self.config.set(
                "geo_timeout_ms",
                js_max(
                    1000.0,
                    or_number(js_number(patch.get("geo_timeout_ms")), 8000.0),
                ),
            );
        }
        if present("follow_proxy_timezone") {
            self.config.set(
                "follow_proxy_timezone",
                patch
                    .get("follow_proxy_timezone")
                    .is_some_and(JsValue::truthy),
            );
        }
        if present("max_failures") {
            self.config.set(
                "max_failures",
                js_max(1.0, or_number(js_number(patch.get("max_failures")), 2.0)),
            );
        }
        if present("boot_grace_min") {
            let n = js_number(patch.get("boot_grace_min"));
            if !n.is_finite() || !(0.0..=120.0).contains(&n) {
                return Err(with_range("invalid_boot_grace_min", 0.0, 120.0));
            }
            self.config.set("boot_grace_min", n);
        }
        if present("enabled") {
            self.config
                .set("enabled", patch.get("enabled").is_some_and(JsValue::truthy));
        }
        if present("disconnect_on_error") {
            self.config.set(
                "disconnect_on_error",
                patch
                    .get("disconnect_on_error")
                    .is_some_and(JsValue::truthy),
            );
        }
        if present("bind_limit") {
            let n = js_number(patch.get("bind_limit"));
            if !is_integer(n) || !(1.0..=32.0).contains(&n) {
                return Err(with_range("invalid_bind_limit", 1.0, 32.0));
            }
            self.config.set("bind_limit", n);
        }
        if present("bind_limit_codex") {
            self.config.set(
                "bind_limit_codex",
                JsValue::from(parse_bind_limit_codex(patch.get("bind_limit_codex"))),
            );
        }
        if present("bind_limit_gemini") {
            self.config.set(
                "bind_limit_gemini",
                js_number(patch.get("bind_limit_gemini")),
            );
        }
        if let Some(v @ JsValue::Bool(_)) = patch.get("ipv6_enabled") {
            self.config.set("ipv6_enabled", v.clone());
        }
        if let Some(ids) = degraded_pool {
            self.set_degraded_pool_ids(ids);
        }
        self.sync_config();
        Ok(changed)
    }

    // -- probe verdicts ----------------------------------------------------

    /// `_bootGraceActive(now)`.
    pub fn boot_grace_active(&self, now_ms: i64) -> bool {
        let min = js_number(self.config.get("boot_grace_min"));
        if !min.is_finite() || min <= 0.0 {
            return false;
        }
        ((now_ms - self.boot_at_ms) as f64) < min * 60_000.0
    }

    /// Rows `probeAll({ onlyEnabled })` measures: not policy-blocked, and enabled
    /// or recoverable (`fail`, or `dead` by a probe — never an operator disable).
    pub fn probe_candidates(&self, only_enabled: bool) -> Vec<String> {
        let v6 = self.ipv6_enabled();
        self.pool
            .rows
            .iter()
            .filter(|p| {
                if crate::socks::proxy_blocked_reason(Some(&JsValue::Object((*p).clone())), v6)
                    .is_some()
                {
                    return false;
                }
                if !only_enabled || p.get("enabled").is_some_and(JsValue::truthy) {
                    return true;
                }
                let st = str_or_empty(p.get("status"));
                st == "fail" || (st == "dead" && p.get("last_error").is_some_and(JsValue::truthy))
            })
            .map(|p| str_or_empty(p.get("id")))
            .collect()
    }

    /// `probeAll` order: local / forwarder rows first, then remote SOCKS rows
    /// (Node staggers the latter 400 ms apart).
    pub fn probe_order(&self, only_enabled: bool) -> Vec<String> {
        let ids = self.probe_candidates(only_enabled);
        let remote = |id: &String| self.pool.row(id).is_some_and(is_remote_socks_probe_row);
        let mut out: Vec<String> = ids.iter().filter(|i| !remote(i)).cloned().collect();
        out.extend(ids.iter().filter(|i| remote(i)).cloned());
        out
    }

    fn host_egress_vm_ids(&self, row: &JsObject) -> Vec<String> {
        let id = str_or_empty(row.get("id"));
        bound_vm_ids_of(row)
            .into_iter()
            .filter(|vm| (self.uses_host_egress)(vm, &id))
            .collect()
    }

    /// `_applyProbeResultInner(p, result, { cascade, vmIds })` at `now_ms`.
    /// Changes only the row's own health columns; returns the schedule-hold side effects.
    pub fn apply_probe_result(
        &mut self,
        proxy_id: &str,
        result: &ProbeResult,
        opts: &ApplyOpts,
        now_ms: i64,
    ) -> Vec<Cascade> {
        let mut out = Vec::new();
        let Some(idx) = self.index_of(proxy_id) else {
            return out;
        };
        let v6 = self.ipv6_enabled();
        let grace = self.boot_grace_active(now_ms);
        let max_fail = {
            let m = self.config.get("max_failures").filter(|v| v.truthy());
            m.map(|v| js_number(Some(v))).unwrap_or(2.0)
        };
        let host_egress = self.host_egress_vm_ids(&self.pool.rows[idx]);
        let p = &mut self.pool.rows[idx];
        if result.scope == ProbeScope::Policy
            || crate::socks::proxy_blocked_reason(Some(&JsValue::Object(p.clone())), v6).is_some()
        {
            return out;
        }
        if result.scope == ProbeScope::Pending {
            return out;
        }
        let enabled = p.get("enabled").is_some_and(JsValue::truthy);
        let status = str_or_empty(p.get("status"));
        let last_error = str_or_empty(p.get("last_error"));
        if !enabled && status == "dead" && last_error.is_empty() {
            return out;
        }
        p.set("last_probe_at", iso_from_ms(now_ms));
        p.set("latency_kind", result.latency_kind.clone());
        p.set("latency_target", result.latency_target.clone());
        p.set(
            "latency_error",
            sanitize_latency_error(Some(&result.latency_error)),
        );
        p.set(
            "endpoint_latency_ms",
            normalize_latency_value(Some(&result.endpoint_latency_ms)),
        );
        p.set(
            "latency_ms",
            normalize_latency_value(Some(&result.latency_ms)),
        );
        if result.scope == ProbeScope::Node {
            if !enabled {
                return out;
            }
            p.set("status", if result.ok { "ok" } else { "fail" });
            p.set(
                "last_error",
                if result.ok {
                    JsValue::Null
                } else {
                    JsValue::from(
                        result
                            .error
                            .clone()
                            .unwrap_or_else(|| "node_unreachable".into()),
                    )
                },
            );
            return out;
        }
        let id = proxy_id.to_string();
        if result.ok || result.scope == ProbeScope::Egress {
            let resume = last_error.contains("egress_down")
                || last_error.contains("proxy_probe_failed")
                || status == "fail"
                || (status == "dead" && !last_error.is_empty());
            p.set("status", "ok");
            p.set("consecutive_failures", 0.0);
            let new_err = if result.scope == ProbeScope::Egress {
                JsValue::from(format!(
                    "egress_down:{}",
                    result.error.clone().unwrap_or_else(|| "down".into())
                ))
            } else {
                JsValue::Null
            };
            p.set("last_error", new_err.clone());
            if resume && !enabled {
                p.set("enabled", true);
            }
            if !opts.no_cascade && p.get("enabled").is_some_and(JsValue::truthy) {
                let ids = opts.vm_ids.clone().unwrap_or_else(|| bound_vm_ids_of(p));
                let affected: Vec<String> = if result.scope == ProbeScope::Egress {
                    host_egress
                        .into_iter()
                        .filter(|v| ids.contains(v))
                        .collect()
                } else {
                    Vec::new()
                };
                for vm in &affected {
                    out.push(Cascade::Disable {
                        vm_id: vm.clone(),
                        reason: new_err.to_js_string(),
                        proxy_id: id.clone(),
                    });
                }
                for vm in ids.iter().filter(|v| !affected.contains(v)) {
                    out.push(Cascade::Enable {
                        vm_id: vm.clone(),
                        reason: "proxy_recovered".into(),
                        proxy_id: id.clone(),
                    });
                }
            }
            return out;
        }
        let failures = js_number(p.get("consecutive_failures"));
        let failures = if failures.is_nan() || failures == 0.0 {
            0.0
        } else {
            failures
        } + 1.0;
        let err = result
            .error
            .clone()
            .unwrap_or_else(|| "probe_failed".into());
        p.set("consecutive_failures", failures);
        p.set("last_error", err.as_str());
        p.set("status", "fail");
        if grace && boot_storm_shaped(&err) {
            p.set("consecutive_failures", failures.min(max_fail - 1.0));
            return out;
        }
        if failures >= max_fail {
            p.set("enabled", false);
            p.set("status", "dead");
            if !opts.no_cascade {
                let ids = opts.vm_ids.clone().unwrap_or_else(|| bound_vm_ids_of(p));
                for vm in ids {
                    out.push(Cascade::Disable {
                        vm_id: vm,
                        reason: format!("proxy_probe_failed:{err}"),
                        proxy_id: id.clone(),
                    });
                }
            }
        }
        out
    }
}

fn split_lines(text: &str) -> impl Iterator<Item = &str> {
    // String(text).split(/\r?\n/)
    text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l))
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, n)` in UTF-16 units (a split surrogate pair is dropped whole).
fn utf16_prefix(s: &str, n: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        used += c.len_utf16();
        if used > n {
            break;
        }
        out.push(c);
    }
    out
}

fn or_number(n: f64, fallback: f64) -> f64 {
    if n == 0.0 || n.is_nan() { fallback } else { n }
}

/// `Math.max(a, b)` (NaN-propagating).
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

/// `parseBindLimitCodex(value)`: integer 0–32, else `None` (`''`/nullish too).
fn parse_bind_limit_codex(v: Option<&JsValue>) -> Option<f64> {
    if is_nullish(v) || matches!(v, Some(JsValue::String(s)) if s.is_empty()) {
        return None;
    }
    let n = js_number(v);
    (is_integer(n) && (0.0..=32.0).contains(&n)).then_some(n)
}

/// `proxy_pool_config.degraded_pool_ids`: the only rows a degraded account may be switched to,
/// kept out of auto-allocation. Empty (or missing) = no dedicated rows, the whole pool is used.
/// Ids of deleted rows stay on the list, so losing the last row never reopens the whole pool.
pub fn degraded_pool_ids_of(config: &JsObject) -> Vec<String> {
    match config.get("degraded_pool_ids") {
        Some(JsValue::Array(items)) => id_list(items),
        _ => Vec::new(),
    }
}

/// A `degraded_pool_*` patch value: an array of strings.
fn parse_id_list(value: &JsValue) -> Result<Vec<String>, PoolError> {
    match value {
        JsValue::Array(items) if items.iter().all(|v| matches!(v, JsValue::String(_))) => {
            Ok(id_list(items))
        }
        _ => Err(PoolError::code("invalid_degraded_pool_ids")),
    }
}

/// The string items, trimmed, without blanks and repeats, in order.
fn id_list(items: &[JsValue]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in items.iter().filter_map(JsValue::as_str).map(js_trim) {
        if !id.is_empty() && !out.iter().any(|x| x == id) {
            out.push(id.to_owned());
        }
    }
    out
}

/// The binding-relevant subset of `proxy_pool_config`.
pub fn pool_config_of(config: &JsObject) -> PoolConfig {
    PoolConfig {
        bind_limit: config.get("bind_limit").cloned().unwrap_or(JsValue::Null),
        bind_limit_codex: config
            .get("bind_limit_codex")
            .cloned()
            .unwrap_or(JsValue::Null),
        bind_limit_gemini: config
            .get("bind_limit_gemini")
            .cloned()
            .unwrap_or(JsValue::Null),
        ipv6_enabled: config.get("ipv6_enabled") == Some(&JsValue::Bool(true)),
        degraded_pool_ids: degraded_pool_ids_of(config),
    }
}

/// `bindLimit()` of a config object.
pub fn bind_limit_of(config: &JsObject) -> f64 {
    clamp_bind_limit(
        config.get("bind_limit").unwrap_or(&JsValue::Null),
        crate::exit::MAX_VMS_PER_PROXY,
    )
}
