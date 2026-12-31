use super::subnet::parse_cidr;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::kind::trimmed;

pub fn normalize_network_mode(value: Option<&JsValue>) -> &'static str {
    match trimmed(value).as_str() {
        "shared" => "shared",
        _ => "per-vm",
    }
}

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

/// One route per address (first wins), sorted; members lacking address or upstream are omitted (fail-closed).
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
    out.sort_by_key(|(k, _)| *k);
    out.into_iter().map(|(_, r)| r).collect()
}
