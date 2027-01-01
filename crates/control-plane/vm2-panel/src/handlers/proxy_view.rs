use serde_json::{Map, Value, json};
use std::collections::HashSet;
use vm2_slot::exit::{BindPlatform, GeminiBinding, ProxySeats, ProxyState};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{obj_to_serde, to_serde};
use vm2_slot::naming::{is_local_egress_proxy, local_egress_node_id};
use vm2_slot::proxy_pool::{bind_limit_of, normalize_latency_value, sanitize_latency_error};
use vm2_slot::socks::{proxy_blocked_reason, socks_proxy_family};

pub const LATENCY_KIND_HTTPS: &str = "https_ttfb";
pub const LATENCY_KIND_DIRECT: &str = "direct";
pub const LATENCY_TARGET_DEFAULT: &str = "https://www.gstatic.com/generate_204";
pub struct SlotFacts<'a> {
    pub vms: &'a [Value],
    pub nodes: &'a [Value],
}

impl SlotFacts<'_> {
    fn node_of(&self, vm_id: &str) -> Option<Option<String>> {
        let vm = self
            .vms
            .iter()
            .find(|v| v.get("id").and_then(Value::as_str) == Some(vm_id))?;
        Some(
            vm.get("node_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        )
    }

    fn is_codex_vm_id(&self, vm_id: &str) -> bool {
        self.vms
            .iter()
            .find(|v| v.get("id").and_then(Value::as_str) == Some(vm_id))
            .is_some_and(crate::handlers::slots::summary::is_codex_vm_val)
    }

    fn bound_codex_ids(&self, ids: &[String]) -> Vec<String> {
        ids.iter()
            .filter(|id| self.is_codex_vm_id(id))
            .cloned()
            .collect()
    }

    fn node_ids(&self) -> Vec<String> {
        self.nodes
            .iter()
            .filter_map(|n| n.get("id").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

fn js(v: Option<&JsValue>) -> Value {
    v.map(to_serde).unwrap_or(Value::Null)
}

fn truthy(v: Option<&JsValue>) -> bool {
    v.is_some_and(JsValue::truthy)
}

fn or_null(v: Option<&JsValue>) -> Value {
    if truthy(v) { js(v) } else { Value::Null }
}

fn num(n: f64) -> Value {
    to_serde(&JsValue::Number(n))
}

pub fn bound_ids(p: &JsObject) -> Vec<String> {
    vm2_slot::exit::bound_vm_ids_of(p)
}

fn ipv6_enabled(config: &JsObject) -> bool {
    config.get("ipv6_enabled") == Some(&JsValue::Bool(true))
}

fn blocked(p: &JsObject, config: &JsObject) -> Option<&'static str> {
    proxy_blocked_reason(Some(&JsValue::Object(p.clone())), ipv6_enabled(config))
}

fn is_local(p: &JsObject) -> bool {
    is_local_egress_proxy(Some(&JsValue::Object(p.clone())))
}

fn owner_of(p: &JsObject) -> Option<String> {
    let s = p
        .get("owner_user_id")
        .filter(|v| !v.is_null())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let t = vm2_slot::jscompat_local::json::js_trim(&s);
    (!t.is_empty()).then(|| t.to_owned())
}

pub fn vm_owner(vm: &Value) -> Option<String> {
    let s = match vm.get("owner_user_id") {
        None | Some(Value::Null) => String::new(),
        Some(v) => vm2_store::jscompat_local::to_js_string(v),
    };
    let t = vm2_store::jscompat_local::js_trim(&s);
    (!t.is_empty()).then(|| t.to_owned())
}

fn latency_view(p: &JsObject, local: bool, out: &mut Map<String, Value>) {
    if local {
        out.insert("latency_ms".into(), json!(0));
        out.insert("latency_kind".into(), json!(LATENCY_KIND_DIRECT));
        out.insert("latency_target".into(), Value::Null);
        out.insert("latency_error".into(), Value::Null);
        out.insert("endpoint_latency_ms".into(), json!(0));
        return;
    }
    if p.get("latency_kind").and_then(JsValue::as_str) != Some(LATENCY_KIND_HTTPS) {
        for k in [
            "latency_ms",
            "latency_kind",
            "latency_target",
            "latency_error",
            "endpoint_latency_ms",
        ] {
            out.insert(k.into(), Value::Null);
        }
        return;
    }
    out.insert(
        "latency_ms".into(),
        to_serde(&normalize_latency_value(p.get("latency_ms"))),
    );
    out.insert("latency_kind".into(), json!(LATENCY_KIND_HTTPS));
    out.insert(
        "latency_target".into(),
        if truthy(p.get("latency_target")) {
            js(p.get("latency_target"))
        } else {
            json!(LATENCY_TARGET_DEFAULT)
        },
    );
    out.insert(
        "latency_error".into(),
        to_serde(&sanitize_latency_error(p.get("latency_error"))),
    );
    out.insert(
        "endpoint_latency_ms".into(),
        to_serde(&normalize_latency_value(p.get("endpoint_latency_ms"))),
    );
}

fn geo_of(p: &JsObject, prefix: &str) -> Value {
    let k = |s: &str| format!("{prefix}{s}");
    if !truthy(p.get(&k("checked_at"))) && !truthy(p.get(&k("ip"))) && !truthy(p.get(&k("error"))) {
        return Value::Null;
    }
    json!({
        "ip": or_null(p.get(&k("ip"))),
        "country": or_null(p.get(&k("country"))),
        "country_code": or_null(p.get(&k("country_code"))),
        "region": or_null(p.get(&k("region"))),
        "city": or_null(p.get(&k("city"))),
        "isp": or_null(p.get(&k("isp"))),
        "timezone": or_null(p.get(&k("timezone"))),
        "checked_at": or_null(p.get(&k("checked_at"))),
        "error": or_null(p.get(&k("error"))),
    })
}

fn row_site(p: &JsObject, site: &str, vm_ids: &[String], latency: &Value) -> Value {
    let st = p.get("status").and_then(JsValue::as_str).unwrap_or("");
    let status = match st {
        "dead" => "fail",
        "ok" | "fail" => st,
        _ => "unknown",
    };
    let last_error = p
        .get("last_error")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let held = !vm_ids.is_empty() && (st == "dead" || last_error.contains("egress_down"));
    json!({
        "site": site,
        "in_use": !vm_ids.is_empty(),
        "vm_ids": vm_ids,
        "status": status,
        "latency_ms": latency,
        "error": or_null(p.get("last_error")),
        "consecutive_failures": consecutive_failures(p),
        "held": held,
        "at": or_null(p.get("last_probe_at")),
    })
}

fn node_site(node_id: &str, vm_ids: &[String]) -> Value {
    json!({
        "site": node_id,
        "in_use": !vm_ids.is_empty(),
        "vm_ids": vm_ids,
        "status": "unknown",
        "latency_ms": Value::Null,
        "error": Value::Null,
        "consecutive_failures": 0,
        "held": false,
        "at": Value::Null,
    })
}

fn consecutive_failures(p: &JsObject) -> Value {
    match p.get("consecutive_failures") {
        Some(v) if v.truthy() => js(Some(v)),
        _ => json!(0),
    }
}

fn probe_sites(
    p: &JsObject,
    facts: &SlotFacts<'_>,
    ids: &[String],
    local: bool,
    latency: &Value,
) -> Value {
    if local {
        let site = local_egress_node_id(&str_of(p.get("id"))).unwrap_or_else(|| "control".into());
        return Value::Array(vec![row_site(p, &site, ids, latency)]);
    }
    let mut control = Vec::new();
    let mut nodes: Vec<(String, Vec<String>)> = Vec::new();
    let mut in_use = 0;
    for vm in ids {
        let Some(site) = facts.node_of(vm) else {
            continue;
        };
        in_use += 1;
        match site {
            None => control.push(vm.clone()),
            Some(n) => match nodes.iter_mut().find(|(k, _)| *k == n) {
                Some((_, l)) => l.push(vm.clone()),
                None => nodes.push((n, vec![vm.clone()])),
            },
        }
    }
    let mut sites = Vec::new();
    if !control.is_empty() || in_use == 0 {
        sites.push(row_site(p, "control", &control, latency));
    } else {
        sites.push(node_site("control", &[]));
    }
    let mut measuring: Vec<String> = facts.node_ids();
    for (n, _) in &nodes {
        if !measuring.contains(n) {
            measuring.push(n.clone());
        }
    }
    for n in measuring {
        let vms = nodes
            .iter()
            .find(|(k, _)| *k == n)
            .map(|(_, l)| l.clone())
            .unwrap_or_default();
        sites.push(node_site(&n, &vms));
    }
    Value::Array(sites)
}

fn str_of(v: Option<&JsValue>) -> String {
    match v {
        None | Some(JsValue::Null) => String::new(),
        Some(x) => x.to_js_string(),
    }
}

pub fn public_proxy(
    p: &JsObject,
    config: &JsObject,
    facts: &SlotFacts<'_>,
    anthropic: Option<&Value>,
) -> Value {
    let ids = bound_ids(p);
    let limit = bind_limit_of(config);
    let proxy = JsValue::Object(p.clone());
    let local = is_local_egress_proxy(Some(&proxy));
    let family = socks_proxy_family(Some(&proxy));
    let mut o = Map::new();
    o.insert("id".into(), js(p.get("id")));
    o.insert("host".into(), js(p.get("host")));
    o.insert("port".into(), js(p.get("port")));
    o.insert("label".into(), or_null(p.get("label")));
    o.insert(
        "has_auth".into(),
        json!(truthy(p.get("username")) || truthy(p.get("password"))),
    );
    o.insert("status".into(), js(p.get("status")));
    o.insert("enabled".into(), js(p.get("enabled")));
    o.insert(
        "blocked_reason".into(),
        proxy_blocked_reason(Some(&proxy), ipv6_enabled(config)).map_or(Value::Null, Value::from),
    );
    o.insert(
        "address_family".into(),
        if family == 0 {
            Value::Null
        } else {
            json!(family)
        },
    );
    o.insert(
        "owner_user_id".into(),
        owner_of(p).map_or(Value::Null, Value::String),
    );
    o.insert(
        "bound_vm_id".into(),
        ids.first().map_or(Value::Null, |s| json!(s)),
    );
    let codex_ids = facts.bound_codex_ids(&ids);
    let claude_count = ids.len().saturating_sub(codex_ids.len());
    o.insert("bound_vm_ids".into(), json!(ids));
    o.insert("bound_count".into(), json!(ids.len()));
    o.insert("bound_claude_count".into(), json!(claude_count));
    o.insert("bound_codex_count".into(), json!(codex_ids.len()));
    o.insert("bound_codex_vm_ids".into(), json!(codex_ids));
    o.insert("bind_limit".into(), num(limit));
    o.insert("bind_limit_codex".into(), num(limit));
    o.insert("bind_limit_gemini".into(), num(limit));
    o.insert("consecutive_failures".into(), consecutive_failures(p));
    latency_view(p, local, &mut o);
    o.insert("node_latency".into(), Value::Null);
    o.insert(
        "probe_sites".into(),
        probe_sites(p, facts, &ids, local, &o["latency_ms"]),
    );
    o.insert("last_probe_at".into(), or_null(p.get("last_probe_at")));
    o.insert("last_error".into(), or_null(p.get("last_error")));
    o.insert("created_at".into(), js(p.get("created_at")));
    let scheme = if local {
        json!("local")
    } else if truthy(p.get("scheme")) {
        js(p.get("scheme"))
    } else {
        json!("socks5")
    };
    o.insert("kind".into(), scheme.clone());
    if local {
        o.insert(
            "node_id".into(),
            local_egress_node_id(&str_of(p.get("id"))).map_or(Value::Null, Value::String),
        );
    }
    o.insert("scheme".into(), scheme);
    o.insert(
        "domain_forward".into(),
        json!(truthy(p.get("domain_forward"))),
    );
    o.insert(
        "dns_disable_svcb_https".into(),
        json!(truthy(p.get("dns_disable_svcb_https"))),
    );
    o.insert("geo".into(), geo_of(p, "geo_"));
    o.insert("geo_v6".into(), geo_of(p, "geo_v6_"));
    o.insert(
        "anthropic".into(),
        anthropic.cloned().unwrap_or(Value::Null),
    );
    Value::Object(o)
}

/// Always overwrite legacy aliases, including on the standalone config endpoint.
pub fn public_config(config: &JsObject) -> Map<String, Value> {
    let mut c = obj_to_serde(config);
    let limit = bind_limit_of(config);
    for key in ["bind_limit", "bind_limit_codex", "bind_limit_gemini"] {
        c.insert(key.into(), num(limit));
    }
    c
}

pub fn can_reveal_cluster_nodes(role: &str) -> bool {
    let r = role.trim().to_lowercase();
    r == "admin" || r == "super"
}

pub fn node_name_of(nodes: &[Value], node_id: &str) -> Value {
    if node_id.is_empty() {
        return Value::Null;
    }
    let node = nodes.iter().find(|n| {
        n.get("id")
            .map(vm2_store::jscompat_local::to_js_string)
            .as_deref()
            == Some(node_id)
    });
    let label = node
        .and_then(|n| n.get("label"))
        .filter(|v| !v.is_null())
        .map(vm2_store::jscompat_local::to_js_string)
        .unwrap_or_default();
    let t = vm2_store::jscompat_local::js_trim(&label);
    if t.is_empty() { Value::Null } else { json!(t) }
}

fn annotate_probe_sites(
    sites: &Value,
    reveal: bool,
    nodes: &[Value],
    owner_vm_ids: Option<&HashSet<String>>,
) -> Value {
    let Some(arr) = sites.as_array() else {
        return sites.clone();
    };
    let mut out = Vec::new();
    for site in arr {
        let mut row = site.as_object().cloned().unwrap_or_default();
        if let Some(owned) = owner_vm_ids {
            if let Some(ids) = site.get("vm_ids").and_then(Value::as_array)
                && !ids.is_empty()
            {
                let kept: Vec<Value> = ids
                    .iter()
                    .filter(|id| owned.contains(&value_string(id)))
                    .cloned()
                    .collect();
                if kept.is_empty() {
                    continue;
                }
                row.insert("vm_ids".into(), Value::Array(kept));
            }
        }
        let name = site.get("site").and_then(Value::as_str).unwrap_or("");
        if reveal && name != "control" {
            row.insert("node_name".into(), node_name_of(nodes, name));
        } else {
            row.remove("node_name");
        }
        out.push(Value::Object(row));
    }
    Value::Array(out)
}

fn value_string(v: &Value) -> String {
    vm2_store::jscompat_local::to_js_string(v)
}

fn annotate_public_local_proxy(
    proxy: Value,
    reveal: bool,
    nodes: &[Value],
    owner_vm_ids: Option<&HashSet<String>>,
) -> Option<Value> {
    let local = ProxyState::from_public(&proxy).local;
    let Value::Object(mut out) = proxy else {
        return None;
    };
    if !local {
        if let Some(owned) = owner_vm_ids {
            for key in ["bound_vm_ids", "bound_codex_vm_ids"] {
                if let Some(Value::Array(ids)) = out.get_mut(key) {
                    ids.retain(|id| id.as_str().is_some_and(|id| owned.contains(id)));
                }
            }
            let first = out["bound_vm_ids"][0].clone();
            out.insert("bound_vm_id".into(), first);
        }
        if let Some(s) = out.get("probe_sites") {
            if s.is_array() {
                out.insert(
                    "probe_sites".into(),
                    annotate_probe_sites(s, reveal, nodes, owner_vm_ids),
                );
            }
        }
        if !reveal {
            out.remove("node_name");
            out.remove("bound_nodes");
        }
        return Some(Value::Object(out));
    }
    let mut ids: Vec<String> = match out.get("bound_vm_ids").and_then(Value::as_array) {
        Some(a) if !a.is_empty() => a
            .iter()
            .map(|v| {
                if v.is_null() || v == &json!(false) || v == &json!("") || v == &json!(0) {
                    String::new()
                } else {
                    value_string(v).trim().to_owned()
                }
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => {
            let single = out
                .get("bound_vm_id")
                .filter(|v| !v.is_null())
                .map(value_string)
                .unwrap_or_default();
            let s = single.trim().to_owned();
            if s.is_empty() { vec![] } else { vec![s] }
        }
    };
    let mut codex: Vec<String> = out
        .get("bound_codex_vm_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| value_string(v).trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if let Some(owned) = owner_vm_ids {
        ids.retain(|id| owned.contains(id));
        if ids.is_empty() {
            return None;
        }
        codex.retain(|id| owned.contains(id));
    }
    out.insert("bound_vm_ids".into(), json!(ids));
    out.insert(
        "bound_vm_id".into(),
        ids.first().map_or(Value::Null, |s| json!(s)),
    );
    out.insert("bound_count".into(), json!(ids.len()));
    out.insert("bound_codex_vm_ids".into(), json!(codex));
    out.insert("bound_codex_count".into(), json!(codex.len()));
    out.insert("bound_claude_count".into(), json!(ids.len() - codex.len()));
    if let Some(s) = out.get("probe_sites").cloned() {
        if s.is_array() {
            out.insert(
                "probe_sites".into(),
                annotate_probe_sites(&s, reveal, nodes, owner_vm_ids),
            );
        }
    }
    let node_id = local_egress_node_id(out.get("id").and_then(Value::as_str).unwrap_or(""));
    out.insert(
        "node_id".into(),
        node_id.clone().map_or(Value::Null, Value::String),
    );
    out.remove("bound_nodes");
    if reveal {
        out.insert(
            "node_name".into(),
            node_id.map_or(Value::Null, |n| node_name_of(nodes, &n)),
        );
    } else {
        out.remove("node_name");
    }
    Some(Value::Object(out))
}

pub struct SnapshotInput<'a> {
    pub rows: &'a [JsObject],
    pub config: &'a JsObject,
    pub facts: SlotFacts<'a>,
    pub probing: bool,
    pub anthropic: &'a dyn Fn(&JsObject) -> Option<Value>,
}

fn snapshot(input: &SnapshotInput<'_>, owner: Option<Option<&str>>) -> Map<String, Value> {
    let limit = bind_limit_of(input.config);
    let proxies: Vec<&JsObject> = match owner {
        None => input.rows.iter().collect(),
        Some(o) => input
            .rows
            .iter()
            .filter(|p| owner_of(p).as_deref() == o)
            .collect(),
    };
    let available: Vec<&&JsObject> = proxies
        .iter()
        .filter(|p| blocked(p, input.config).is_none())
        .collect();
    let enabled = |p: &JsObject| truthy(p.get("enabled"));
    let status = |p: &JsObject| {
        p.get("status")
            .and_then(JsValue::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let unused = available
        .iter()
        .filter(|p| enabled(p) && bound_ids(p).is_empty() && status(p) != "dead")
        .count();
    let open = available
        .iter()
        .filter(|p| {
            if !enabled(p) || status(p) == "dead" {
                return false;
            }
            (bound_ids(p).len() as f64) < limit
        })
        .count();
    let bound = proxies.iter().filter(|p| !bound_ids(p).is_empty()).count();
    let dead = proxies
        .iter()
        .filter(|p| !enabled(p) || status(p) == "dead")
        .count();
    let ok = available
        .iter()
        .filter(|p| enabled(p) && status(p) == "ok")
        .count();
    let mut slots_used: usize = 0;
    let mut codex_slots_used: usize = 0;
    for p in &proxies {
        let ids = bound_ids(p);
        let codex_count = input.facts.bound_codex_ids(&ids).len();
        codex_slots_used += codex_count;
        // ProxyPool::bind applies one limit across all VM platforms.
        slots_used += ids.len();
    }
    let total = proxies.len();
    let mut out = Map::new();
    out.insert("config".into(), Value::Object(public_config(input.config)));
    out.insert(
        "totals".into(),
        json!({
            "total": total,
            "free": unused,
            "open": open,
            "bound": bound,
            "ok": ok,
            "dead": dead,
            "blocked": total - available.len(),
            "probing": input.probing,
            "slots_used": slots_used,
            "slots_cap": num(total as f64 * limit),
            "codex_slots_used": codex_slots_used,
            "codex_slots_cap": num(total as f64 * limit),
            "bind_limit": num(limit),
            "bind_limit_codex": num(limit),
            "bind_limit_gemini": num(limit),
        }),
    );
    out.insert(
        "proxies".into(),
        Value::Array(
            proxies
                .iter()
                .map(|p| public_proxy(p, input.config, &input.facts, (input.anthropic)(p).as_ref()))
                .collect(),
        ),
    );
    out
}

pub fn pool_snapshot(input: &SnapshotInput<'_>) -> Map<String, Value> {
    snapshot(input, None)
}

pub fn panel_snapshot(
    input: &SnapshotInput<'_>,
    role: &str,
    owner_user_id: Option<&str>,
) -> Map<String, Value> {
    let reveal = can_reveal_cluster_nodes(role);
    let owner: Option<String> = if role == "user" {
        owner_user_id
            .map(|o| vm2_store::jscompat_local::js_trim(o).to_owned())
            .filter(|o| !o.is_empty())
    } else {
        None
    };
    let mut snap = if role == "user" {
        let o = owner
            .clone()
            .unwrap_or_else(|| "__missing_tenant_id__".into());
        snapshot(input, Some(Some(o.as_str())))
    } else {
        snapshot(input, None)
    };
    let owner_vm_ids: Option<HashSet<String>> = owner.as_ref().map(|o| {
        input
            .facts
            .vms
            .iter()
            .filter(|vm| vm_owner(vm).as_deref() == Some(o.as_str()))
            .map(|vm| vm.get("id").map(value_string).unwrap_or_default())
            .collect()
    });
    let mut proxies = match snap.remove("proxies") {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    };
    if let Some(owned) = owner_vm_ids.as_ref() {
        let shown: HashSet<String> = proxies
            .iter()
            .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let locals: Vec<Value> = input
            .rows
            .iter()
            .filter(|p| {
                is_local(p)
                    && !shown.contains(&str_of(p.get("id")))
                    && bound_ids(p).iter().any(|id| owned.contains(id))
            })
            .map(|p| public_proxy(p, input.config, &input.facts, (input.anthropic)(p).as_ref()))
            .collect();
        let mut merged = locals;
        merged.extend(proxies);
        proxies = merged;
    }
    let proxies: Vec<Value> = proxies
        .into_iter()
        .filter_map(|p| {
            annotate_public_local_proxy(p, reveal, input.facts.nodes, owner_vm_ids.as_ref())
        })
        .collect();
    snap.insert("proxies".into(), Value::Array(proxies));
    let mut ids: Vec<String> = vec!["control".into()];
    ids.extend(input.facts.node_ids());
    if let Some(o) = owner.as_ref() {
        let mine: HashSet<String> = input
            .facts
            .vms
            .iter()
            .filter(|vm| vm_owner(vm).as_deref() == Some(o.as_str()))
            .map(|vm| {
                vm.get("node_id")
                    .filter(|v| vm2_store::jscompat_local::truthy(v))
                    .map(value_string)
                    .unwrap_or_else(|| "control".into())
            })
            .collect();
        ids.retain(|id| mine.contains(id));
    }
    let machines: Vec<Value> = ids
        .iter()
        .map(|id| {
            let name = if id == "control" {
                json!("德国主控")
            } else if reveal {
                node_name_of(input.facts.nodes, id)
            } else {
                Value::Null
            };
            json!({ "id": id, "name": name })
        })
        .collect();
    snap.insert("machines".into(), Value::Array(machines));
    snap
}

pub(super) fn add_binding_options(row: &mut Value, limit: usize, gemini: Option<&GeminiBinding>) {
    let state = ProxyState::from_public(row);
    let vm = ProxySeats::new(
        row["bound_count"].as_u64().unwrap_or_default() as usize,
        limit as f64,
    );
    let choice = |platform| {
        let reason = state.new_binding_reason(platform, vm, gemini);
        json!({"selectable": reason.is_none(), "reason": reason})
    };
    row["eligibility"] = json!({
        "claude": choice(BindPlatform::Claude),
        "codex": choice(BindPlatform::Codex),
        "gemini": choice(BindPlatform::Gemini),
    });
    row["seats"] = json!({
        "claude_codex": {"used":vm.used, "limit":vm.limit},
        "gemini": {"used":gemini.map(|g| g.used), "limit":vm.limit},
    });
}
