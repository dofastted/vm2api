//! Shared egress mode and the `vm_ip → proxy_url` routes sent to each node's helper.

use super::subnet::parse_cidr;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::kind::trimmed;

/// `normalizeNetworkMode(value, fallback)`.
pub fn normalize_network_mode(value: Option<&JsValue>) -> &'static str {
    match trimmed(value).as_str() {
        "shared" => "shared",
        _ => "per-vm",
    }
}

/// One member of a node's shared helper.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Member {
    pub vm_id: String,
    pub ip: String,
    pub proxy_url: String,
}

fn ip_to_int(v: &str) -> Option<u32> {
    parse_cidr(&format!("{}/32", jsjson::js_trim(v))).map(|c| c.network)
}

fn route(vm_ip: &str, proxy_url: &str) -> JsValue {
    let mut o = JsObject::new();
    o.set("vm_ip", vm_ip);
    o.set("proxy_url", proxy_url);
    JsValue::Object(o)
}

/// `sharedRoutes(members)`: one route per address (first wins), sorted by address;
/// members without an address or upstream are left out (refused fail-closed).
pub fn shared_routes(members: &[Member]) -> Vec<JsValue> {
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<(u32, JsValue)> = Vec::new();
    for m in members {
        let ip = jsjson::js_trim(&m.ip).to_string();
        let url = jsjson::js_trim(&m.proxy_url).to_string();
        if ip.is_empty() || url.is_empty() || seen.contains(&ip) {
            continue;
        }
        seen.push(ip.clone());
        out.push((ip_to_int(&ip).unwrap_or(0), route(&ip, &url)));
    }
    // Array.prototype.sort is stable.
    out.sort_by_key(|(k, _)| *k);
    out.into_iter().map(|(_, r)| r).collect()
}
