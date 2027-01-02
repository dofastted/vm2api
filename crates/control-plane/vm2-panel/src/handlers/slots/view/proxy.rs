use super::*;

fn bound_vm_ids(p: &Value) -> Vec<String> {
    let norm = |vals: &[Value]| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for v in vals {
            let s = trim(&string_or_empty(Some(v))).to_owned();
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        }
        out
    };
    match p.get("bound_vm_ids") {
        Some(Value::Array(a)) if !a.is_empty() => return norm(a),
        _ => {}
    }
    match p.get("bound_vm_id") {
        Some(Value::Array(a)) => norm(a),
        Some(Value::String(s)) if !trim(s).is_empty() => {
            let t = trim(s);
            if t.starts_with('[') {
                serde_json::from_str::<Value>(t)
                    .ok()
                    .and_then(|v| v.as_array().map(|a| norm(a)))
                    .unwrap_or_default()
            } else if t.contains(',') {
                norm(&t.split(',').map(|x| json!(x)).collect::<Vec<_>>())
            } else {
                norm(&[json!(t)])
            }
        }
        Some(Value::Number(_)) => norm(&[p["bound_vm_id"].clone()]),
        _ => Vec::new(),
    }
}

fn is_local_egress_id(id: Option<&Value>) -> bool {
    let s = trim(&string_or_empty(id)).to_owned();
    s == "px-local" || s.starts_with("px-local-")
}

fn is_local_egress_proxy(p: Option<&Value>) -> bool {
    vm2_slot::naming::is_local_egress_proxy(p.map(from_serde).as_ref())
}

fn socks_proxy_family(p: Option<&Value>) -> u8 {
    vm2_slot::socks::socks_proxy_family(p.map(from_serde).as_ref())
}

fn proxy_blocked_reason(p: Option<&Value>, ipv6: bool) -> Option<&'static str> {
    vm2_slot::socks::proxy_blocked_reason(p.map(from_serde).as_ref(), ipv6)
}

pub(super) fn can_reveal_cluster_nodes(role: &str) -> bool {
    matches!(trim(role).to_lowercase().as_str(), "admin" | "super")
}

pub(super) fn node_name_of(nodes: &[Value], id: &str) -> Value {
    let node = nodes
        .iter()
        .find(|n| truthy(Some(n)) && string(n.get("id")) == id);
    let label = trim(&string_or_empty(node.and_then(|n| n.get("label")))).to_owned();
    if label.is_empty() {
        Value::Null
    } else {
        json!(label)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ProxyIndex {
    len: usize,
    by_vm: HashMap<String, usize>,
    by_id: HashMap<String, usize>,
}

impl ProxyIndex {
    pub fn new(proxies: &[Value]) -> Self {
        let mut ix = Self {
            len: proxies.len(),
            by_vm: HashMap::with_capacity(proxies.len()),
            by_id: HashMap::with_capacity(proxies.len()),
        };
        for (n, p) in proxies.iter().enumerate() {
            for vid in bound_vm_ids(p) {
                ix.by_vm.entry(vid).or_insert(n);
            }
            if let Some(Value::String(id)) = p.get("id") {
                ix.by_id.entry(id.clone()).or_insert(n);
            }
        }
        ix
    }

    pub fn find<'a>(
        &self,
        proxies: &'a [Value],
        vid: &str,
        id: Option<&Value>,
    ) -> Option<&'a Value> {
        if proxies.len() != self.len {
            return find_proxy_linear(proxies, vid, id);
        }
        if truthy(id) {
            if let Some(Value::String(s)) = id {
                return self.by_id.get(s.as_str()).map(|&n| &proxies[n]);
            }
            return proxies.iter().find(|p| p.get("id") == id);
        }
        self.by_vm.get(vid).map(|&n| &proxies[n])
    }
}

fn find_proxy_linear<'a>(proxies: &'a [Value], vid: &str, id: Option<&Value>) -> Option<&'a Value> {
    if truthy(id) {
        return proxies.iter().find(|p| p.get("id") == id);
    }
    proxies
        .iter()
        .find(|p| !vid.is_empty() && bound_vm_ids(p).contains(&vid.to_owned()))
}

pub(super) fn merge_vm_proxy(v: &Value, i: &ListInputs, role: &str) -> (Value, bool, bool) {
    let list = i
        .proxy_pool
        .as_ref()
        .and_then(|s| s.get("proxies"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let id = or(&[path(Some(v), &["proxy", "id"]), v.get("proxy_id")]);
    let vid = string(v.get("id"));
    let hit = if list.is_empty() {
        None
    } else {
        i.proxy_index
            .get_or_init(|| ProxyIndex::new(list))
            .find(list, &vid, id)
    };
    let base = v
        .get("proxy")
        .filter(|b| truthy(Some(b)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let configured = truthy(base.get("host"))
        || truthy(base.get("url"))
        || truthy(base.get("id"))
        || truthy(v.get("proxy_id"))
        || hit.is_some();
    if !configured {
        return (Value::Null, false, false);
    }
    let host_raw = or(&[at(hit, "host"), base.get("host")]);
    let norm_host = vm2_slot::socks::normalize_socks_host(&string_or_empty(host_raw));
    let host = if !norm_host.is_empty() {
        json!(norm_host)
    } else {
        or_null(&[at(hit, "host"), base.get("host")])
    };
    let url_auth = match base.get("url") {
        Some(Value::String(u)) => {
            static AUTH: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r"//[^/@]+@").expect("re"));
            AUTH.is_match(u)
        }
        _ => false,
    };
    let scheme = or(&[at(hit, "scheme"), base.get("scheme")])
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            json!(
                if is_local_egress_id(at(hit, "id")) || is_local_egress_id(base.get("id")) {
                    "local"
                } else {
                    "socks5"
                }
            )
        });
    let family = match socks_proxy_family(Some(&base)) {
        0 => Value::Null,
        f => json!(f),
    };
    let node_lat = if truthy(v.get("node_id")) {
        path(hit, &["node_latency", &string(v.get("node_id"))]).filter(|x| truthy(Some(x)))
    } else {
        None
    };
    let (lat, scope) = match node_lat {
        Some(n) => (
            coalesce(&[n.get("latency_ms")])
                .cloned()
                .unwrap_or(Value::Null),
            json!("node"),
        ),
        None => (
            coalesce(&[at(hit, "latency_ms")])
                .cloned()
                .unwrap_or(Value::Null),
            if hit.is_some() {
                json!("control")
            } else {
                Value::Null
            },
        ),
    };
    let mut p = Obj::new();
    p.set(
        "id",
        or_null(&[at(hit, "id"), base.get("id"), v.get("proxy_id")]),
    )
    .set("host", host)
    .set(
        "port",
        coalesce(&[at(hit, "port"), base.get("port")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set("label", or_null(&[at(hit, "label")]))
    .set("scheme", scheme)
    .set(
        "has_auth",
        match hit {
            Some(h) if present(h.get("has_auth")) => h["has_auth"].clone(),
            _ => json!(url_auth),
        },
    )
    .set(
        "status",
        coalesce(&[at(hit, "status")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "enabled",
        coalesce(&[at(hit, "enabled")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "blocked_reason",
        match hit {
            Some(h) => or_null(&[h.get("blocked_reason")]),
            None => proxy_blocked_reason(Some(&base), i.ipv6_enabled)
                .map(|s| json!(s))
                .unwrap_or(Value::Null),
        },
    )
    .set(
        "address_family",
        if truthy(at(hit, "address_family")) {
            hit.and_then(|h| h.get("address_family"))
                .cloned()
                .unwrap_or_default()
        } else {
            family
        },
    )
    .set("latency_ms", lat)
    .set("latency_scope", scope)
    .set("last_error", or_null(&[at(hit, "last_error")]))
    .set("last_probe_at", or_null(&[at(hit, "last_probe_at")]))
    .set("geo", or_null(&[at(hit, "geo")]))
    .set("configured", true);
    let pv = p.build();
    if is_local_egress_proxy(Some(&pv))
        || is_local_egress_proxy(hit)
        || is_local_egress_proxy(Some(&base))
    {
        let node_id = trim(&string_or_empty(v.get("node_id"))).to_owned();
        let mut m = match pv {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        m.insert(
            "node_id".into(),
            if node_id.is_empty() {
                Value::Null
            } else {
                json!(node_id)
            },
        );
        if can_reveal_cluster_nodes(role) {
            m.insert(
                "node_name".into(),
                if node_id.is_empty() {
                    Value::Null
                } else {
                    node_name_of(&i.cluster_nodes, &node_id)
                },
            );
        }
        let pv = Value::Object(m);
        let can = can_import_credential(v, hit, &base, i.ipv6_enabled);
        return (pv, true, can);
    }
    let can = can_import_credential(v, hit, &base, i.ipv6_enabled);
    (pv, true, can)
}

fn can_import_credential(v: &Value, hit: Option<&Value>, base: &Value, ipv6: bool) -> bool {
    let blocked = match hit {
        Some(h) => truthy(h.get("blocked_reason")),
        None => proxy_blocked_reason(v.get("proxy"), ipv6).is_some(),
    };
    if blocked {
        return false;
    }
    if let Some(h) = hit {
        let st = h.get("status").and_then(Value::as_str);
        return truthy(h.get("enabled")) && st != Some("dead") && st != Some("fail");
    }
    let scheme = string_or_empty(or(&[base.get("scheme"), base.get("kind")])).to_lowercase();
    let host = string_or_empty(base.get("host")).to_lowercase();
    if is_local_egress_id(base.get("id")) || scheme == "local" || host == "local" {
        return true;
    }
    truthy(base.get("url"))
        || (truthy(base.get("host")) && truthy(base.get("port")))
        || truthy(v.get("proxy_id"))
}

pub fn ipv6_enabled_of(proxy_pool: Option<&Value>) -> bool {
    proxy_pool.and_then(|p| p.pointer("/config/ipv6_enabled")) == Some(&Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_index_matches_linear_lookup_for_bound_vm_and_proxy_id() {
        let proxies = vec![
            json!({ "id": "px-1", "bound_vm_id": "vm-1", "host": "1.1.1.1" }),
            json!({ "id": "px-2", "bound_vm_ids": ["vm-2", "vm-3"], "host": "2.2.2.2" }),
            json!({ "id": "px-2", "bound_vm_id": "vm-2", "host": "2.2.2.9" }),
            json!({ "id": "px-free", "host": "3.3.3.3" }),
            json!({ "id": 99, "host": "4.4.4.4" }),
        ];
        let ix = ProxyIndex::new(&proxies);
        let cases: &[(&str, Option<Value>)] = &[
            ("vm-1", None),
            ("vm-2", Some(json!("px-free"))),
            ("vm-3", None),
            ("vm-unbound", Some(json!("px-free"))),
            ("vm-dup-id", Some(json!("px-2"))),
            ("vm-num-id", Some(json!(99))),
            ("vm-miss", Some(json!("px-missing"))),
            ("", Some(json!("px-1"))),
            ("", None),
        ];
        for (vid, pid) in cases {
            let scan = find_proxy_linear(&proxies, vid, pid.as_ref()).map(|p| p as *const Value);
            let hit = ix
                .find(&proxies, vid, pid.as_ref())
                .map(|p| p as *const Value);
            assert_eq!(hit, scan, "vid={vid:?} pid={pid:?}");
        }
        assert_eq!(
            ix.find(&proxies[..2], "vm-2", None),
            find_proxy_linear(&proxies[..2], "vm-2", None)
        );
        let i = ListInputs {
            proxy_pool: Some(json!({ "proxies": proxies })),
            ..Default::default()
        };
        let out = enrich_vm(
            &json!({ "id": "vm-3", "platform": "anthropic" }),
            &i,
            "admin",
            0.0,
        );
        assert!(i.proxy_index.get().is_some());
        assert_eq!(out["proxy"]["host"], "2.2.2.2");
        for id in ["px-free", "px-missing"] {
            let vm = json!({"id":"vm-2", "proxy_id":"px-2", "proxy":{"id":id}});
            let out = enrich_vm(&vm, &i, "admin", 0.0);
            assert_eq!(out["proxy_id"], id);
            assert_ne!(out["proxy"]["host"], "2.2.2.2");
            assert_eq!(ix.find(&proxies[..2], "vm-2", Some(&json!(id))), None);
        }
    }
}
