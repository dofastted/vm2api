//! The kin-proxy / kin-egress helper config (`egress.json`) — port of
//! `vm/egress.mjs:957-1212` (DNS upstreams, `translatePanelPoolConfig`,
//! `translateProxyRowMetadata`) and `egressConfigFor` / `egressConfigBody`
//! (:1741-1784).
//!
//! The body bytes matter twice: kin-proxy reads them, and the control plane
//! compares them to decide reuse / SIGHUP reload / restart. A byte drift here
//! would restart every helper (cutting every slot's connections) on the first
//! ensure after the switch.

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, is_js_whitespace};
use crate::kind::{str_or_empty, trimmed};
use crate::proxy_pool::{is_local_forwarder_host, js_number};
use crate::socks::proxy_blocked_reason;

/// `DNS_UPSTREAMS` (mirrors kin-egress `DefaultDNSUpstreams` and proxy-core).
pub const DNS_UPSTREAMS: [&str; 6] = [
    "https://1.1.1.1/dns-query",
    "https://8.8.8.8/dns-query",
    "8.8.8.8:53",
    "1.1.1.1:53",
    "https://cloudflare-dns.com/dns-query",
    "https://dns.google/dns-query",
];
pub const DNS_PRIMARY_AUTO: &str = "auto";

fn label_ok(label: &str) -> bool {
    let b = label.as_bytes();
    if b.is_empty() || b.len() > 63 {
        return false;
    }
    let an = |c: &u8| c.is_ascii_alphanumeric();
    an(&b[0]) && an(&b[b.len() - 1]) && b.iter().all(|c| an(c) || *c == b'-')
}

/// `validDnsPrimary(value)`.
pub fn valid_dns_primary(value: &JsValue) -> bool {
    let JsValue::String(value) = value else {
        return false;
    };
    if value == DNS_PRIMARY_AUTO || DNS_UPSTREAMS.contains(&value.as_str()) {
        return true;
    }
    if value.chars().any(|c| {
        is_js_whitespace(c) || (c as u32) <= 0x1f || c == '\u{7f}' || matches!(c, '\\' | ',' | '#')
    }) {
        return false;
    }
    // /%(?![a-f0-9]{2})/i
    let b = value.as_bytes();
    for (i, c) in b.iter().enumerate() {
        if *c == b'%'
            && !(b.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
                && b.get(i + 2).is_some_and(u8::is_ascii_hexdigit))
        {
            return false;
        }
    }
    // /^https:\/\/(\[[^\]]+\]|[^/:?#]+)(?::([0-9]+))?(?:[/?]|$)/
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let (host, after) = if let Some(r) = rest.strip_prefix('[') {
        let Some(close) = r.find(']') else {
            return false;
        };
        if close == 0 {
            return false;
        }
        (&rest[..close + 2], &rest[close + 2..])
    } else {
        let end = rest.find(['/', ':', '?', '#']).unwrap_or(rest.len());
        if end == 0 {
            return false;
        }
        (&rest[..end], &rest[end..])
    };
    let after = if let Some(p) = after.strip_prefix(':') {
        let digits = p.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            // `(?::([0-9]+))?` is optional: then the next char must be / ? or end — ':' is neither.
            return false;
        }
        let n = js_number(Some(&JsValue::from(&p[..digits])));
        if !(1.0..=65535.0).contains(&n) {
            return false;
        }
        &p[digits..]
    } else {
        after
    };
    if !(after.is_empty() || after.starts_with('/') || after.starts_with('?')) {
        return false;
    }
    if host.contains('@') {
        return false;
    }
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if url.scheme() != "https"
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some_and(|f| !f.is_empty())
    {
        return false;
    }
    if host.starts_with('[') {
        return true;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    host.encode_utf16().count() <= 253 && host.split('.').all(label_ok)
}

/// `dnsUpstreamChain(primary)`: `""` for auto/invalid, else primary first then the built-ins.
pub fn dns_upstream_chain(primary: &JsValue) -> String {
    if primary == &JsValue::from(DNS_PRIMARY_AUTO) || !valid_dns_primary(primary) {
        return String::new();
    }
    let p = primary.to_js_string();
    let mut out = vec![p.clone()];
    out.extend(
        DNS_UPSTREAMS
            .iter()
            .filter(|u| **u != p)
            .map(|s| (*s).to_string()),
    );
    out.join(",")
}

/// `proxyDnsEmptyTypes(proxy)`: `[64, 65]` when the row blocks SVCB/HTTPS.
pub fn proxy_dns_empty_types(proxy: Option<&JsValue>) -> Vec<f64> {
    if proxy.and_then(|p| p.get("dns_disable_svcb_https")) == Some(&JsValue::Bool(true)) {
        vec![64.0, 65.0]
    } else {
        Vec::new()
    }
}

/// `translatePanelPoolConfig(poolConfig, { env })`.
#[derive(Clone, Debug, PartialEq)]
pub struct TranslatedPoolConfig {
    pub probe: JsObject,
    pub fsm: Option<JsObject>,
    pub dns_upstream: String,
    pub default_dns_empty_types: Vec<f64>,
    pub ipv6_enabled: Option<bool>,
}

fn js_round(n: f64) -> f64 {
    (n + 0.5).floor()
}

pub fn translate_panel_pool_config(
    pool: Option<&JsObject>,
    internal_probe_env: bool,
) -> Option<TranslatedPoolConfig> {
    let pc = pool?;
    let present = |k: &str| !matches!(pc.get(k), None | Some(JsValue::Null));
    let mut probe = JsObject::new();
    probe.set(
        "enabled",
        internal_probe_env && pc.get("enabled") != Some(&JsValue::Bool(false)),
    );
    if present("probe_interval_min") {
        let n = js_number(pc.get("probe_interval_min"));
        if n.is_finite() && n > 0.0 {
            probe.set("interval_ms", js_round(n * 60_000.0));
        }
    }
    if present("probe_timeout_ms") {
        let n = js_number(pc.get("probe_timeout_ms"));
        if n.is_finite() && n > 0.0 {
            probe.set("timeout_ms", js_round(n));
        }
    }
    let mut fsm = JsObject::new();
    if present("max_failures") {
        let n = js_number(pc.get("max_failures"));
        if n.is_finite() && n >= 1.0 {
            fsm.set("cooldown_threshold", js_round(n));
        }
    }
    if present("boot_grace_min") {
        let n = js_number(pc.get("boot_grace_min"));
        if n.is_finite() && n >= 0.0 {
            fsm.set("boot_grace_ms", js_round(n * 60_000.0));
        }
    }
    let dns_upstream = match pc.get("dns_primary") {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => dns_upstream_chain(v),
    };
    Some(TranslatedPoolConfig {
        probe,
        fsm: (!fsm.is_empty()).then_some(fsm),
        dns_upstream,
        default_dns_empty_types: if pc.get("dns_disable_svcb_https") == Some(&JsValue::Bool(true)) {
            vec![64.0, 65.0]
        } else {
            Vec::new()
        },
        ipv6_enabled: pc
            .contains_key("ipv6_enabled")
            .then(|| pc.get("ipv6_enabled") == Some(&JsValue::Bool(true))),
    })
}

/// `isLocalForwarderProxy(proxy)` (host, or the URL's hostname when no host).
pub fn is_local_forwarder_proxy(proxy: &JsValue) -> bool {
    let mut host = str_or_empty(proxy.get("host"));
    if host.is_empty() {
        let raw = match proxy.get("url").filter(|v| v.truthy()) {
            Some(u) => Some(u.to_js_string()),
            None => proxy
                .get("proxy_url")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string),
        };
        if let Some(raw) = raw {
            match url::Url::parse(&raw) {
                Ok(u) => host = u.host_str().unwrap_or("").to_string(),
                Err(_) => return false,
            }
        }
    }
    is_local_forwarder_host(&host)
}

fn js_string_of(v: Option<&JsValue>) -> String {
    match v {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => v.to_js_string(),
    }
}

/// `translateProxyRowMetadata(proxy, { ipv6Enabled, entityId, entityKind })`.
pub fn translate_proxy_row_metadata(
    proxy: Option<&JsValue>,
    ipv6_enabled: Option<bool>,
    entity_id: &str,
    entity_kind: &str,
) -> JsObject {
    let mut out = JsObject::new();
    let Some(p @ JsValue::Object(_)) = proxy else {
        let eid = jsjson::js_trim(entity_id);
        let ekind = jsjson::js_trim(entity_kind);
        if !eid.is_empty() {
            out.set("entity_id", eid);
        }
        if !ekind.is_empty() {
            out.set("entity_kind", ekind);
        }
        return out;
    };
    let pid = match p.get("id").filter(|v| v.truthy()) {
        Some(v) => v.to_js_string(),
        None => str_or_empty(p.get("proxy_id")),
    };
    let pid = jsjson::js_trim(&pid);
    if !pid.is_empty() {
        out.set("proxy_id", pid);
    }
    if p.get("domain_forward") == Some(&JsValue::Bool(true)) {
        out.set("domain_forward", true);
    }
    if p.get("dns_disable_svcb_https") == Some(&JsValue::Bool(true)) {
        out.set(
            "dns_empty_types",
            JsValue::Array(vec![JsValue::from(64.0), JsValue::from(65.0)]),
        );
    }
    // Strict manual-disable rule: `enabled === false && last_error === null`.
    if p.get("enabled") == Some(&JsValue::Bool(false))
        && p.get("last_error") == Some(&JsValue::Null)
    {
        out.set("manually_disabled", true);
    }
    let blocked = p.get("policy_blocked") == Some(&JsValue::Bool(true))
        || ipv6_enabled.is_some_and(|v6| proxy_blocked_reason(Some(p), v6).is_some());
    if blocked {
        out.set("policy_blocked", true);
    }
    if p.get("tls_probe_required") == Some(&JsValue::Bool(true)) || is_local_forwarder_proxy(p) {
        out.set("tls_probe_required", true);
    }
    let tenant = match p.get("owner_user_id") {
        None | Some(JsValue::Null) => js_string_of(p.get("tenant_id")),
        Some(v) => v.to_js_string(),
    };
    let tenant = jsjson::js_trim(&tenant);
    if !tenant.is_empty() {
        out.set("tenant_id", tenant);
    }
    let eid = if entity_id.is_empty() {
        str_or_empty(p.get("entity_id"))
    } else {
        entity_id.to_string()
    };
    let eid = jsjson::js_trim(&eid);
    if !eid.is_empty() {
        out.set("entity_id", eid);
    }
    let ekind = if entity_kind.is_empty() {
        str_or_empty(p.get("entity_kind"))
    } else {
        entity_kind.to_string()
    };
    let ekind = jsjson::js_trim(&ekind);
    if !ekind.is_empty() {
        out.set("entity_kind", ekind);
    }
    out
}

/// Inputs of `egressConfigFor`.
#[derive(Clone, Debug, Default)]
pub struct EgressConfigInput<'a> {
    pub proxy_id: &'a str,
    pub proxy_url: &'a str,
    pub listen_tcp: &'a str,
    pub listen_dns: &'a str,
    /// `dnsUpstream`: `None` = undefined (take the pool's chain).
    pub dns_upstream: Option<&'a str>,
    pub dns_empty_types: Vec<f64>,
    pub domain_forward: bool,
    /// Shared helper route table (`[{ vm_ip, proxy_url, ... }]`).
    pub routes: Vec<JsValue>,
    pub pool_config: Option<&'a JsObject>,
    pub proxy: Option<&'a JsValue>,
    /// `engine === 'go'` (Go kin-egress); default Rust kin-proxy.
    pub engine_go: bool,
    /// `KIN_PROXY_INTERNAL_PROBE=1`.
    pub internal_probe_env: bool,
}

/// `egressConfigFor(...)`: the helper's config object, keys in Node's order.
pub fn egress_config_for(i: &EgressConfigInput<'_>) -> JsObject {
    let translated = if i.engine_go {
        None
    } else {
        translate_panel_pool_config(i.pool_config, i.internal_probe_env)
    };
    let dns_upstream = match i.dns_upstream {
        Some(d) => d.to_string(),
        None => translated
            .as_ref()
            .map(|t| t.dns_upstream.clone())
            .unwrap_or_default(),
    };
    let mut cfg = JsObject::new();
    cfg.set("proxy_id", i.proxy_id);
    cfg.set("proxy_url", i.proxy_url);
    cfg.set("listen_tcp", i.listen_tcp);
    cfg.set("listen_dns", i.listen_dns);
    if !dns_upstream.is_empty() {
        cfg.set("dns_upstream", dns_upstream);
    }
    if !i.dns_empty_types.is_empty() {
        cfg.set(
            "dns_empty_types",
            JsValue::Array(
                i.dns_empty_types
                    .iter()
                    .map(|n| JsValue::from(*n))
                    .collect(),
            ),
        );
    }
    if i.domain_forward && !(i.engine_go && !i.routes.is_empty()) {
        cfg.set("domain_forward", true);
    }
    if !i.engine_go && i.routes.is_empty() {
        if let Some(p @ JsValue::Object(_)) = i.proxy {
            let meta = translate_proxy_row_metadata(
                Some(p),
                translated.as_ref().and_then(|t| t.ipv6_enabled),
                "",
                "",
            );
            for k in ["tls_probe_required", "manually_disabled", "policy_blocked"] {
                if meta.get(k) == Some(&JsValue::Bool(true)) {
                    cfg.set(k, true);
                }
            }
            if let Some(t) = meta.get("tenant_id").filter(|v| v.truthy()) {
                cfg.set("tenant_id", t.clone());
            }
        }
    }
    if let Some(t) = &translated {
        if let Some(fsm) = &t.fsm {
            cfg.set("fsm", fsm.clone());
        }
        cfg.set("probe", t.probe.clone());
    }
    if !i.routes.is_empty() {
        let routes = if i.engine_go {
            i.routes
                .iter()
                .map(|r| {
                    let mut o = JsObject::new();
                    o.set("vm_ip", js_string_of(r.get("vm_ip")));
                    o.set("proxy_url", js_string_of(r.get("proxy_url")));
                    JsValue::Object(o)
                })
                .collect()
        } else {
            i.routes.clone()
        };
        cfg.set("routes", JsValue::Array(routes));
    }
    cfg
}

/// `egressConfigBody(cfg)`: `JSON.stringify(cfg, null, 2) + "\n"`.
pub fn egress_config_body(cfg: &JsObject) -> String {
    let mut s = jsjson::stringify_pretty(&JsValue::Object(cfg.clone()));
    s.push('\n');
    s
}

/// `trimmed` re-export for callers building entity ids.
pub fn trim_id(v: Option<&JsValue>) -> String {
    trimmed(v)
}
