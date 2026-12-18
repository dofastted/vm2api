//! Shared egress (one bridge + one helper per node, opt-in via
//! `runtime.egress_mode = 'shared'`) — port of `vm/shared-egress.mjs` and the
//! shared-claim helpers of `vm/egress.mjs:2712-2795`.
//!
//! The route table is an exit contract like any other: `vm_ip → proxy_url`.
//! A stale or duplicated entry would send one slot out through another
//! slot's proxy (an exit change by the back door), which is why routes are
//! pruned against live endpoints and claims and merged by replacement.

use super::subnet::{SubnetAllocator, SubnetError, format_ip, parse_cidr, probe_index};
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::kind::{str_or_empty, trimmed};
use crate::naming::{is_shared_mode_vm, shared_network_name};

pub const DEFAULT_SHARED_PREFIX: u32 = 20;
pub const MAX_HOST_PROBE: u64 = 512;
pub const SHARED_CLAIM_TTL_MS: i64 = 10 * 60 * 1000;

/// `sharedIpOf(vm)`.
pub fn shared_ip_of(vm: &JsValue) -> String {
    trimmed(vm.get("runtime").and_then(|r| r.get("shared_ip")))
}

/// `sharedNodeIdForVm(vm)`.
pub fn shared_node_id_for_vm(vm: &JsValue) -> String {
    trimmed(vm.get("node_id"))
}

/// `sharedNodeIdFromNetwork(name)`: `Some("")` for the control plane's network.
pub fn shared_node_id_from_network(name: &str) -> Option<String> {
    let rest = name.strip_prefix(crate::naming::SHARED_NETWORK_PREFIX)?;
    if rest.is_empty() {
        return Some(String::new());
    }
    rest.strip_prefix('-').map(str::to_string)
}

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

/// `sharedMembersOf(vms, { nodeId, proxyUrlOf })`.
pub fn shared_members_of(
    vms: &[JsValue],
    node_id: &str,
    proxy_url_of: impl Fn(&JsValue) -> String,
) -> Vec<Member> {
    let node = jsjson::js_trim(node_id);
    vms.iter()
        .filter(|vm| vm.get("id").is_some_and(JsValue::truthy) && is_shared_mode_vm(vm))
        .filter(|vm| shared_node_id_for_vm(vm) == node)
        .map(|vm| Member {
            vm_id: vm.get("id").map(JsValue::to_js_string).unwrap_or_default(),
            ip: shared_ip_of(vm),
            proxy_url: jsjson::js_trim(&proxy_url_of(vm)).to_string(),
        })
        .collect()
}

/// `hostRange(subnet)`: usable host addresses (network+2 .. broadcast-1).
pub fn host_range(subnet: &str) -> Option<(u32, u32, u64)> {
    let c = parse_cidr(subnet)?;
    let first = u64::from(c.network) + 2;
    let last = u64::from(c.network) + c.size - 2;
    if last < first {
        return None;
    }
    Some((first as u32, last as u32, last - first + 1))
}

fn ip_to_int(v: &str) -> Option<u32> {
    parse_cidr(&format!("{}/32", jsjson::js_trim(v))).map(|c| c.network)
}

/// `allocateHostIp(vmId, { subnet, taken, maxProbe })`.
pub fn allocate_host_ip(
    vm_id: &str,
    subnet: &str,
    taken: &[String],
    max_probe: u64,
) -> Result<String, String> {
    let (first, last, total) =
        host_range(subnet).ok_or_else(|| format!("invalid shared subnet: {subnet}"))?;
    let mut used = std::collections::BTreeSet::new();
    for t in taken {
        if let Some(a) = ip_to_int(t).filter(|a| *a >= first && *a <= last) {
            used.insert(u64::from(a - first));
        }
    }
    let idx = probe_index(vm_id, total, |i| used.contains(&i), max_probe).ok_or_else(|| {
        format!(
            "shared subnet {subnet} is full ({} of {total} addresses in use)",
            used.len()
        )
    })?;
    Ok(format_ip(first + idx as u32))
}

/// `assignSharedIp(vm, { subnet, taken })`: keep the recorded address unless
/// someone else now holds it. Returns `(ip, reused, displaced)`.
pub fn assign_shared_ip(
    vm: &JsValue,
    subnet: &str,
    taken: &[String],
) -> Result<(String, bool, Option<String>), String> {
    let existing = shared_ip_of(vm);
    if !existing.is_empty() && !taken.iter().any(|t| jsjson::js_trim(t) == existing) {
        return Ok((existing, true, None));
    }
    let ip = allocate_host_ip(&str_or_empty(vm.get("id")), subnet, taken, MAX_HOST_PROBE)?;
    Ok((ip, false, (!existing.is_empty()).then_some(existing)))
}

/// `allocateSharedSubnet(nodeId, { pool, taken })`.
pub fn allocate_shared_subnet(
    node_id: &str,
    pool: &str,
    taken: &[super::subnet::Cidr],
) -> Result<String, SubnetError> {
    SubnetAllocator::new(pool, DEFAULT_SHARED_PREFIX, taken)?
        .allocate(&shared_network_name(node_id))
}

/// `sharedCapacity(subnet, taken)`: `(total, used, free)`.
pub fn shared_capacity(subnet: &str, taken: &[String]) -> (u64, u64, u64) {
    let Some((first, last, total)) = host_range(subnet) else {
        return (0, 0, 0);
    };
    let used = taken
        .iter()
        .filter_map(|t| ip_to_int(t))
        .filter(|a| *a >= first && *a <= last)
        .count() as u64;
    (total, used, total.saturating_sub(used))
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

/// `unroutedMembers(members)`.
pub fn unrouted_members(members: &[Member]) -> Vec<String> {
    let routed: Vec<String> = shared_routes(members)
        .iter()
        .map(|r| str_or_empty(r.get("vm_ip")))
        .collect();
    members
        .iter()
        .filter(|m| !routed.contains(&jsjson::js_trim(&m.ip).to_string()))
        .map(|m| {
            if m.vm_id.is_empty() {
                m.ip.clone()
            } else {
                m.vm_id.clone()
            }
        })
        .collect()
}

/// `pruneSharedRoutes(routes, liveIps, { keep })`.
pub fn prune_shared_routes(
    routes: &[JsValue],
    live_ips: &[String],
    keep: &[String],
) -> Vec<JsValue> {
    let live: Vec<String> = live_ips
        .iter()
        .chain(keep)
        .map(|s| jsjson::js_trim(s).to_string())
        .filter(|s| !s.is_empty())
        .collect();
    routes
        .iter()
        .filter(|r| live.contains(&trimmed(r.get("vm_ip"))))
        .cloned()
        .collect()
}

/// `routesAsMembers(routes)`.
pub fn routes_as_members(routes: &[JsValue]) -> Vec<Member> {
    routes
        .iter()
        .map(|r| Member {
            vm_id: String::new(),
            ip: trimmed(r.get("vm_ip")),
            proxy_url: trimmed(r.get("proxy_url")),
        })
        .collect()
}

/// `mergeSharedRoute(routes, member)`: replace the entry for this address.
pub fn merge_shared_route(routes: &[JsValue], member: &Member) -> Vec<JsValue> {
    let ip = jsjson::js_trim(&member.ip).to_string();
    let url = jsjson::js_trim(&member.proxy_url).to_string();
    let others: Vec<JsValue> = routes
        .iter()
        .filter(|r| trimmed(r.get("vm_ip")) != ip)
        .cloned()
        .collect();
    let mut members: Vec<Member> = others
        .iter()
        .map(|r| Member {
            vm_id: String::new(),
            ip: str_or_empty(r.get("vm_ip")),
            proxy_url: str_or_empty(r.get("proxy_url")),
        })
        .collect();
    if !ip.is_empty() && !url.is_empty() {
        members.push(Member {
            vm_id: member.vm_id.clone(),
            ip,
            proxy_url: url,
        });
    }
    shared_routes(&members)
}

/// `readSharedClaims(...)` on an already-read document: unexpired `{ vmId: { ip, at } }`.
pub fn live_claims(doc: &JsValue, now_ms: i64) -> Vec<(String, String, f64)> {
    let mut out = Vec::new();
    let Some(claims) = doc.get("claims").and_then(JsValue::as_object) else {
        return out;
    };
    for (vm, entry) in claims.iter() {
        let ip = trimmed(entry.get("ip"));
        let at = crate::proxy_pool::js_number(entry.get("at"));
        if ip.is_empty() || !at.is_finite() || (now_ms as f64) - at > SHARED_CLAIM_TTL_MS as f64 {
            continue;
        }
        out.push((vm.to_string(), ip, at));
    }
    out
}
