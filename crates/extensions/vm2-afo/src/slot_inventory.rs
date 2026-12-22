//! Read-only slot inventory: orphaned resources and dead slots
//! (`legacy/node/src/lib/vm/slot-inventory.mjs` `buildInventory`).
//!
//! [`build_inventory`] is a pure function over the snapshot a collector read (slot files, DB rows,
//! docker listings, Gemini environments, CRAG intent files, egress residue), in Node's
//! `collectSnapshot` shape and field names. Anything the collector could not read is `null` in
//! the snapshot, and every check that depends on it is reported as skipped instead of turning the
//! gap into orphans.

use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use vm2_panel::handlers::slots::js;

pub const INVENTORY_VERSION: u64 = 2;

const HOUR: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * HOUR;
/// Scheduler node types that name a slot; others (api_endpoint, …) live in their own registries.
const VM_NODE_TYPES: [&str; 2] = ["claude_vm", "codex_vm"];

/// `NOT_COVERED`: checks that need in-process state the read-only inventory cannot see.
pub fn not_covered() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "B4".into(),
        json!(
            "force 删槽留在节点上的残留要等退役流水线记录 deferred_remote 后才能单独列出（现在归入 B1）"
        ),
    );
    m.insert(
        "C2".into(),
        json!("watchdog / kernelFaults 只在控制面进程内存里，需要进程内接口"),
    );
    m.insert(
        "E2".into(),
        json!("Rust 调度器没有列节点的接口（engine.rs 只增不删），等 forget-node 接口"),
    );
    m.insert(
        "F4".into(),
        json!("Gemini 换代理清封要看事件流，盘点只列当前状态"),
    );
    m
}

/// `str(v)`: `v == null ? '' : String(v)`.
fn s(v: Option<&Value>) -> String {
    js::string_nullish(v)
}

/// The inventory's `truthy` for PG flags: `v === true || v === 1 || v === '1' || v === 't'`.
fn pg_true(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        Some(Value::String(s)) => s == "1" || s == "t",
        _ => false,
    }
}

/// `ms(v)`: epoch ms from seconds, ms, digit strings (pg BIGINT) or a date string.
fn ms(v: Option<&Value>) -> Option<f64> {
    let scale = |f: f64| if f > 1e12 { f } else { f * 1000.0 };
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if t.is_empty() => None,
        Some(Value::Number(n)) => n.as_f64().map(scale),
        Some(Value::String(t)) if t.bytes().all(|b| b.is_ascii_digit()) => {
            t.parse::<f64>().ok().map(scale)
        }
        Some(other) => js::date_parse(&js::string(Some(other))).filter(|f| f.is_finite()),
    }
}

fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.get(k)
}

fn path<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    js::path(Some(v), keys)
}

/// `a || b || null`.
fn or_null(vals: &[Option<&Value>]) -> Value {
    js::or_null(vals)
}

/// `Object.keys(x).length > 0` for a truthy `x`.
fn has_keys(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::String(t)) => !t.is_empty(),
        _ => false,
    }
}

fn arr(v: Option<&Value>) -> Option<&Vec<Value>> {
    v.and_then(Value::as_array)
}

fn vm_email(vm: &Value) -> Value {
    or_null(&[
        path(vm, &["claude", "email"]),
        path(vm, &["codex", "email"]),
        get(vm, "email"),
    ])
}

fn vm_has_credential(vm: &Value) -> bool {
    let presence = |k: &str| {
        let o = get(vm, k).filter(|v| js::truthy(Some(v)));
        vm2_oauth::monitor::has_credential_presence(Some(o.unwrap_or(&Value::Null)))
    };
    presence("claude") || presence("codex") || js::truthy(get(vm, "has_token"))
}

fn js_vm(vm: &Value) -> vm2_slot::jscompat_local::json::JsValue {
    vm2_slot::json_bridge::from_serde(vm)
}

/// `vmProvider(vm)`: `normalizeVmKind(vm).platform`.
pub fn vm_provider(vm: &Value) -> &'static str {
    vm2_slot::kind::normalize_vm_kind(&js_vm(vm)).platform()
}

/// Host Codex and host runtimes run no container of their own (`hasContainer`).
fn has_container(vm: &Value, codex_require_vm: bool) -> bool {
    let j = js_vm(vm);
    let host = vm2_slot::kind::is_host_runtime(&j);
    let host_codex = vm2_slot::kind::is_codex_vm(&j) && (host || !codex_require_vm);
    !host && !host_codex
}

fn is_stopped_on_purpose(vm: &Value) -> bool {
    let status = s(get(vm, "status")).to_lowercase();
    status == "stopped"
        || status == "disabled"
        || path(vm, &["runtime", "stopped"]) == Some(&Value::Bool(true))
        || path(vm, &["auto_stop", "state"]).and_then(Value::as_str) == Some("completed")
}

/// One classification for Claude, Codex and Gemini (`deathClass`).
fn death_class(
    provider: &str,
    reason: Option<&str>,
    auto_stopped: bool,
    since: Option<f64>,
    now: f64,
    extra: Option<&'static str>,
) -> Option<&'static str> {
    if let Some(r) = reason
        && let Some(ended) = vm2_oauth::revocation::death_lifecycle_status_of(provider, r)
    {
        return Some(if ended == "banned" {
            "dead_account"
        } else {
            "dead_token"
        });
    }
    if auto_stopped {
        return Some("auto_stopped");
    }
    if extra.is_some() {
        return extra;
    }
    if reason.is_some() && since.is_some_and(|t| now - t > DAY) {
        return Some("unknown_unschedulable_24h");
    }
    None
}

fn slot_summary(vm: &Value, extra: Vec<(&str, Value)>) -> Map<String, Value> {
    let mut m = Map::new();
    if let Some(id) = get(vm, "id") {
        m.insert("id".into(), id.clone());
    }
    m.insert("slot_code".into(), or_null(&[get(vm, "slot_code")]));
    m.insert("email".into(), vm_email(vm));
    m.insert("status".into(), or_null(&[get(vm, "status")]));
    m.insert(
        "node".into(),
        get(vm, "node_id")
            .filter(|v| js::truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!("local")),
    );
    m.insert("owner_user_id".into(), or_null(&[get(vm, "owner_user_id")]));
    m.insert("note".into(), or_null(&[get(vm, "note")]));
    for (k, v) in extra {
        m.insert(k.into(), v);
    }
    m
}

/// Docker lists images by full id, containers by name, short id or full id: compare bare hex.
fn image_key(v: Option<&Value>) -> String {
    let t = s(v);
    t.strip_prefix("sha256:").map(str::to_owned).unwrap_or(t)
}

fn detail(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// `{ k: obj.k }` that drops the key when `obj.k` is undefined (JSON.stringify semantics).
fn put(m: &mut Map<String, Value>, k: &str, v: Option<&Value>) {
    if let Some(v) = v {
        m.insert(k.into(), v.clone());
    }
}

struct Builder {
    items: Vec<Value>,
    coverage: Map<String, Value>,
}

impl Builder {
    fn add(&mut self, check: &str, id: Option<&Value>, detail: Map<String, Value>) {
        let mut m = Map::new();
        m.insert("check".into(), json!(check));
        let id = match id {
            None | Some(Value::Null) => Value::Null,
            Some(v) => Value::String(js::string(Some(v))),
        };
        m.insert("id".into(), id);
        for (k, v) in detail {
            m.insert(k, v);
        }
        self.items.push(Value::Object(m));
    }

    fn mark(&mut self, check: &str, value: String) {
        if !self.coverage.contains_key(check) {
            self.coverage.insert(check.into(), Value::String(value));
        }
    }

    fn skip(&mut self, checks: &[&str], why: &str) {
        for c in checks {
            self.mark(c, format!("skipped: {why}"));
        }
    }
}

/// `buildInventory(snapshot, { now })`. `codex_require_vm` is `KIN_CODEX_REQUIRE_VM === '1'`.
pub fn build_inventory(snap: &Value, now_ms: i64, codex_require_vm: bool) -> Value {
    let now = now_ms as f64;
    let mut b = Builder {
        items: Vec::new(),
        coverage: Map::new(),
    };
    let empty = Vec::new();
    let vms: &Vec<Value> = arr(snap.get("vms")).unwrap_or(&empty);
    let vm_by_id: HashMap<String, &Value> = vms.iter().map(|v| (s(get(v, "id")), v)).collect();
    let gemini_envs: Option<&Vec<Value>> = arr(path(snap, &["gemini", "environments"]));
    let gemini_ids: HashSet<String> = gemini_envs
        .map(|e| e.iter().map(|e| s(get(e, "id"))).collect())
        .unwrap_or_default();
    let id_str = |id: Option<&Value>| -> Option<String> {
        match id {
            None | Some(Value::Null) => None,
            Some(v) => Some(js::string(Some(v))),
        }
    };
    let has_vm = |id: Option<&Value>| id_str(id).is_some_and(|i| vm_by_id.contains_key(&i));
    // true / false, or None when the id is Gemini-shaped and the Gemini list was not read.
    let known = |id: Option<&Value>, gemini_provider: bool| -> Option<bool> {
        if let Some(i) = id_str(id)
            && (vm_by_id.contains_key(&i) || gemini_ids.contains(&i))
        {
            return Some(true);
        }
        let gemini = gemini_provider || s(id).starts_with("gemini");
        if gemini && gemini_envs.is_none() {
            None
        } else {
            Some(false)
        }
    };
    let db = snap.get("db").filter(|v| v.is_object());
    let table = |name: &str| -> Option<&Vec<Value>> { db.and_then(|d| arr(d.get(name))) };
    let proxies = table("proxies");

    // ---- A1 / A3 proxies
    let mut bound_by: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(proxies) = proxies {
        b.mark("A1", "ok".into());
        b.mark("A3", "ok".into());
        for p in proxies {
            if js::truthy(get(p, "deleted_at")) {
                continue;
            }
            let ids = vm2_store::repos::proxies::parse_bound_vm_ids(
                get(p, "bound_vm_id").unwrap_or(&Value::Null),
            );
            bound_by.insert(s(get(p, "id")), ids.clone());
            let missing: Vec<String> = ids
                .iter()
                .filter(|id| known(Some(&json!(id)), false) == Some(false))
                .cloned()
                .collect();
            if !missing.is_empty() {
                let still: Vec<String> = ids
                    .iter()
                    .filter(|id| !missing.contains(id))
                    .cloned()
                    .collect();
                b.add(
                    "A1",
                    get(p, "id"),
                    detail(vec![
                        ("missing_vm_ids", json!(missing)),
                        ("still_bound", json!(still)),
                        ("label", or_null(&[get(p, "label")])),
                        ("exit_ip", or_null(&[get(p, "geo_ip")])),
                    ]),
                );
            }
            if ids.is_empty()
                && pg_true(get(p, "enabled"))
                && s(get(p, "status")) != "dead"
                && !js::truthy(get(p, "retired_for"))
            {
                b.add(
                    "A3",
                    get(p, "id"),
                    detail(vec![
                        ("owner_user_id", or_null(&[get(p, "owner_user_id")])),
                        ("platform_pool", json!(!js::truthy(get(p, "owner_user_id")))),
                        ("exit_ip", or_null(&[get(p, "geo_ip")])),
                        ("label", or_null(&[get(p, "label")])),
                        ("status", or_null(&[get(p, "status")])),
                    ]),
                );
            }
        }
    } else {
        b.skip(&["A1", "A3"], "proxies not read");
    }

    // ---- A2_full egress residue of deleted proxies
    if let Some(r) = snap.get("egressResidue").filter(|v| js::truthy(Some(v))) {
        let unavailable: Vec<String> = arr(r.get("unavailable"))
            .map(|u| u.iter().map(|x| js::string(Some(x))).collect())
            .unwrap_or_default();
        b.mark(
            "A2_full",
            if unavailable.is_empty() {
                "ok".into()
            } else {
                format!("partial: unreadable {}", unavailable.join(","))
            },
        );
        for it in arr(r.get("items")).unwrap_or(&empty) {
            let id = or_null(&[get(it, "name"), get(it, "key")]);
            let mut d = Map::new();
            put(&mut d, "kind", get(it, "kind"));
            d.insert("reason".into(), or_null(&[get(it, "reason")]));
            b.add("A2_full", Some(&id), d);
        }
    } else {
        b.skip(&["A2_full"], "egress residue not scanned");
    }

    // ---- containers: B1 / B2 / A2 / F3 / G1
    let hosts = arr(snap.get("hosts"));
    if let Some(hosts) = hosts {
        b.mark("B1", "ok".into());
        b.mark("B2", "ok".into());
        b.mark("F3", "ok".into());
        b.mark("G1", "ok".into());
        if proxies.is_some() {
            b.mark("A2", "ok".into());
        } else {
            b.skip(&["A2"], "proxies not read");
        }
        // vm id -> [(host, name, state)]
        let mut slot_containers: HashMap<String, Vec<String>> = HashMap::new();
        for h in hosts {
            let host_id = get(h, "id");
            if js::truthy(get(h, "error")) {
                let mut d = Map::new();
                put(&mut d, "host", host_id);
                d.insert(
                    "error".into(),
                    json!(format!("无法读取: {}", s(get(h, "error")))),
                );
                b.add("B1", None, d);
                continue;
            }
            for c in arr(get(h, "containers")).unwrap_or(&empty) {
                let label = |k: &str| {
                    path(c, &["labels", k])
                        .filter(|v| js::truthy(Some(v)))
                        .cloned()
                };
                let vm_id = label("kin.vm.id");
                let egress_vm = label("kin.egress.vm");
                let egress_proxy = label("kin.egress.proxy");
                let base = |extra: Vec<(&str, Option<&Value>)>| {
                    let mut d = Map::new();
                    put(&mut d, "host", host_id);
                    for (k, v) in extra {
                        put(&mut d, k, v);
                    }
                    d
                };
                if let Some(vm_id) = vm_id {
                    slot_containers
                        .entry(js::string(Some(&vm_id)))
                        .or_default()
                        .push(s(host_id));
                    if known(Some(&vm_id), false) == Some(false) {
                        let mut d = base(vec![
                            ("container", get(c, "name")),
                            ("state", get(c, "state")),
                        ]);
                        d.insert("role".into(), json!("slot"));
                        put(&mut d, "image", get(c, "image"));
                        b.add("B1", Some(&vm_id), d);
                    }
                } else if let Some(egress_vm) = egress_vm {
                    if known(Some(&egress_vm), false) == Some(false) {
                        let mut d = base(vec![
                            ("container", get(c, "name")),
                            ("state", get(c, "state")),
                        ]);
                        d.insert("role".into(), json!("egress"));
                        b.add("B1", Some(&egress_vm), d);
                    } else if let Some(vm) = vm_by_id.get(&js::string(Some(&egress_vm)))
                        && is_stopped_on_purpose(vm)
                        && s(get(c, "state")) == "running"
                    {
                        let d = base(vec![("container", get(c, "name"))]);
                        b.add("F3", Some(&egress_vm), d);
                    }
                } else if let Some(egress_proxy) = egress_proxy
                    && proxies.is_some()
                {
                    let reason = match bound_by.get(&js::string(Some(&egress_proxy))) {
                        None => Some("代理行不存在"),
                        Some(ids) if ids.is_empty() => Some("代理无人绑定"),
                        Some(ids) => {
                            if s(get(c, "state")) == "running" {
                                let live: Vec<&&Value> =
                                    ids.iter().filter_map(|id| vm_by_id.get(id)).collect();
                                if !live.is_empty() && live.iter().all(|v| is_stopped_on_purpose(v))
                                {
                                    let mut d = base(vec![("container", get(c, "name"))]);
                                    d.insert("vm_ids".into(), json!(ids));
                                    b.add("F3", Some(&egress_proxy), d);
                                }
                            }
                            None
                        }
                    };
                    if let Some(reason) = reason {
                        let mut d = base(vec![
                            ("container", get(c, "name")),
                            ("state", get(c, "state")),
                        ]);
                        d.insert("reason".into(), json!(reason));
                        b.add("A2", Some(&egress_proxy), d);
                    }
                }
            }
        }
        let host_ids: HashSet<String> = hosts
            .iter()
            .filter(|h| !js::truthy(get(h, "error")))
            .map(|h| s(get(h, "id")))
            .collect();
        for vm in vms {
            if !has_container(vm, codex_require_vm) || is_stopped_on_purpose(vm) {
                continue;
            }
            let host = get(vm, "node_id")
                .filter(|v| js::truthy(Some(v)))
                .map_or_else(|| "local".to_owned(), |v| js::string(Some(v)));
            if !host_ids.contains(&host) {
                continue;
            }
            let found = slot_containers
                .get(&s(get(vm, "id")))
                .is_some_and(|hs| hs.iter().any(|h| *h == host));
            if !found {
                b.add(
                    "B2",
                    get(vm, "id"),
                    slot_summary(vm, vec![("expected_host", json!(host))]),
                );
            }
        }
        // G1: kin images no container on that host uses, other than the base images.
        let base_images: HashSet<String> = arr(snap.get("baseImages"))
            .map(|a| a.iter().map(|x| js::string(Some(x))).collect())
            .unwrap_or_default();
        for h in hosts {
            if js::truthy(get(h, "error")) {
                continue;
            }
            let Some(images) = arr(get(h, "images")) else {
                continue;
            };
            let mut used: HashSet<String> = HashSet::new();
            for c in arr(get(h, "containers")).unwrap_or(&empty) {
                for v in [s(get(c, "image")), image_key(get(c, "image_id"))] {
                    if !v.is_empty() {
                        used.insert(v);
                    }
                }
            }
            for img in images {
                let tags: Vec<String> = arr(get(img, "tags"))
                    .map(|t| t.iter().map(|x| js::string(Some(x))).collect())
                    .unwrap_or_default();
                let kin = |t: &String| {
                    let l = t.to_lowercase();
                    l.contains("kin") || l.contains("vm2api") || l.contains("crag")
                };
                if !tags.iter().any(kin) {
                    continue;
                }
                if used.contains(&image_key(get(img, "id")))
                    || tags
                        .iter()
                        .any(|t| used.contains(t) || base_images.contains(t))
                {
                    continue;
                }
                let mut d = Map::new();
                put(&mut d, "host", get(h, "id"));
                d.insert(
                    "kind".into(),
                    json!(if tags.iter().any(|t| t.contains("/vm2api:")) {
                        "control_plane"
                    } else {
                        "slot"
                    }),
                );
                d.insert(
                    "ref".into(),
                    tags.first()
                        .filter(|t| !t.is_empty())
                        .map_or(Value::Null, |t| json!(t)),
                );
                d.insert(
                    "bytes".into(),
                    get(img, "bytes").cloned().unwrap_or(Value::Null),
                );
                d.insert("created".into(), or_null(&[get(img, "created")]));
                b.add("G1", get(img, "id"), d);
            }
        }
    } else {
        b.skip(&["A2", "B1", "B2", "F3", "G1"], "no docker listing");
    }

    // ---- B3 slot dirs vs records
    if let Some(dirs) = arr(snap.get("vmDirs")) {
        b.mark("B3", "ok".into());
        let mut seen = HashSet::new();
        let dirs: Vec<String> = dirs
            .iter()
            .map(|d| js::string(Some(d)))
            .filter(|d| seen.insert(d.clone()))
            .collect();
        let dir_set: HashSet<&String> = dirs.iter().collect();
        for d in &dirs {
            if !vm_by_id.contains_key(d) {
                b.add(
                    "B3",
                    Some(&json!(d)),
                    detail(vec![("kind", json!("dir_without_record"))]),
                );
            }
        }
        for vm in vms {
            if !dir_set.contains(&s(get(vm, "id"))) {
                let mut d = detail(vec![("kind", json!("record_without_dir"))]);
                d.extend(slot_summary(vm, Vec::new()));
                b.add("B3", get(vm, "id"), d);
            }
        }
        for c in arr(snap.get("chatFiles")).unwrap_or(&empty) {
            if !has_vm(Some(c)) {
                b.add(
                    "B3",
                    Some(c),
                    detail(vec![("kind", json!("chat_without_record"))]),
                );
            }
        }
    } else {
        b.skip(&["B3"], "no vm dir listing");
    }

    // ---- C1 CRAG intents
    if let Some(crag) = snap
        .get("crag")
        .and_then(Value::as_object)
        .filter(|_| js::truthy(snap.get("crag")))
    {
        b.mark("C1", "ok".into());
        for (scope, st) in crag {
            if !js::truthy(Some(st)) {
                continue;
            }
            if let Some(ri) = get(st, "roster_intent").filter(|v| js::truthy(Some(v))) {
                let id = or_null(&[get(ri, "vm_id")]);
                b.add(
                    "C1",
                    Some(&id),
                    detail(vec![
                        ("scope", json!(scope)),
                        ("kind", json!("roster_intent")),
                        ("blocks_host", json!(true)),
                        ("intent", ri.clone()),
                    ]),
                );
            }
            for kind in ["redeem_intent", "sync_pending"] {
                if js::truthy(get(st, kind)) {
                    b.add(
                        "C1",
                        None,
                        detail(vec![
                            ("scope", json!(scope)),
                            ("kind", json!(kind)),
                            ("blocks_host", json!(true)),
                        ]),
                    );
                }
            }
            for d in arr(get(st, "deferred_releases")).unwrap_or(&empty) {
                let id = or_null(&[get(d, "vm_id")]);
                let exists = known(get(d, "vm_id"), scope == "gemini");
                b.add(
                    "C1",
                    Some(&id),
                    detail(vec![
                        ("scope", json!(scope)),
                        ("kind", json!("deferred_release")),
                        ("slot_exists", exists.map_or(Value::Null, Value::Bool)),
                        ("entry", d.clone()),
                    ]),
                );
            }
        }
    } else {
        b.skip(&["C1"], "no crag files");
    }

    // ---- D1 / D2 / E1 scheduler + pool state + DB mirror
    if db.is_some() {
        let unread = |names: &[&str]| -> Vec<String> {
            names
                .iter()
                .filter(|n| table(n).is_none())
                .map(|n| (*n).to_owned())
                .collect()
        };
        let node_known = |ty: &str, id: Option<&Value>| -> bool {
            if VM_NODE_TYPES.contains(&ty) {
                return has_vm(id);
            }
            if ty == "gemini_env" {
                let i = s(id);
                return gemini_envs.is_none()
                    || gemini_ids.contains(&i)
                    || gemini_ids.contains(&format!("gemini-{i}"));
            }
            true
        };
        type Hit = (Value, Vec<(&'static str, Value)>, Option<&'static str>);
        let node_rule = |r: &Value, extra: Vec<(&'static str, Value)>| -> Option<Hit> {
            if node_known(&s(get(r, "node_type")), get(r, "node_id")) {
                return None;
            }
            let mut ex = vec![(
                "node_type",
                get(r, "node_type").cloned().unwrap_or(Value::Null),
            )];
            ex.extend(extra);
            Some((get(r, "node_id").cloned().unwrap_or(Value::Null), ex, None))
        };
        let d1_tables: [&str; 8] = [
            "vm_pool_members",
            "scheduler_pool_members",
            "scheduler_node_penalties",
            "scheduler_sticky_bindings",
            "sticky_sessions",
            "accounts",
            "account_runtime",
            "slot_identities",
        ];
        let d1_rule = |tbl: &str, r: &Value| -> Option<Hit> {
            let vm_id = get(r, "vm_id");
            let vm_id_v = || vm_id.cloned().unwrap_or(Value::Null);
            match tbl {
                "vm_pool_members" => (!has_vm(vm_id)).then(|| {
                    (
                        vm_id_v(),
                        vec![("pool_id", get(r, "pool_id").cloned().unwrap_or(Value::Null))],
                        None,
                    )
                }),
                "scheduler_pool_members" => node_rule(
                    r,
                    vec![("pool_id", get(r, "pool_id").cloned().unwrap_or(Value::Null))],
                ),
                "scheduler_node_penalties" | "scheduler_sticky_bindings" => {
                    node_rule(r, Vec::new())
                }
                "sticky_sessions" => {
                    (js::truthy(vm_id) && !has_vm(vm_id)).then(|| (vm_id_v(), Vec::new(), None))
                }
                "accounts" => {
                    (js::truthy(vm_id) && known(vm_id, false) == Some(false)).then(|| {
                        (
                            vm_id_v(),
                            vec![("last_used_at", or_null(&[get(r, "last_used_at")]))],
                            None,
                        )
                    })
                }
                "account_runtime" => (js::truthy(vm_id) && known(vm_id, false) == Some(false))
                    .then(|| (vm_id_v(), Vec::new(), None)),
                "slot_identities" => {
                    if !pg_true(get(r, "active")) {
                        return None;
                    }
                    let raw = js::or(&[get(r, "raw_id"), get(r, "slot_id")])
                        .cloned()
                        .unwrap_or(Value::Null);
                    let gemini = s(get(r, "provider")) == "gemini";
                    let slot_id = get(r, "slot_id");
                    let bare = json!(
                        s(slot_id)
                            .strip_prefix("gemini:")
                            .map(str::to_owned)
                            .unwrap_or_else(|| s(slot_id))
                    );
                    let states = [
                        known(Some(&raw), gemini),
                        known(slot_id, gemini),
                        known(Some(&bare), gemini),
                    ];
                    if states.iter().any(|st| *st != Some(false)) {
                        return None;
                    }
                    Some((
                        raw,
                        vec![
                            (
                                "provider",
                                get(r, "provider").cloned().unwrap_or(Value::Null),
                            ),
                            (
                                "slot_code",
                                get(r, "slot_code").cloned().unwrap_or(Value::Null),
                            ),
                        ],
                        Some("slot_identities(active)"),
                    ))
                }
                _ => None,
            }
        };
        let d1_missing = unread(&d1_tables);
        b.mark(
            "D1",
            if d1_missing.is_empty() {
                "ok".into()
            } else {
                format!("partial: unread {}", d1_missing.join(","))
            },
        );
        let mut tally: Vec<Map<String, Value>> = Vec::new();
        let mut tally_ix: HashMap<String, usize> = HashMap::new();
        for tbl in d1_tables {
            for r in table(tbl).unwrap_or(&empty) {
                let Some((id, extra, label)) = d1_rule(tbl, r) else {
                    continue;
                };
                let label = label.unwrap_or(tbl);
                let key = format!("{label}:{}", js::string(Some(&id)));
                let ix = *tally_ix.entry(key).or_insert_with(|| {
                    let mut t = Map::new();
                    t.insert("table".into(), json!(label));
                    t.insert("id".into(), id.clone());
                    t.insert("rows".into(), json!(0));
                    for (k, v) in extra {
                        t.insert(k.into(), v);
                    }
                    tally.push(t);
                    tally.len() - 1
                });
                let rows = tally[ix]["rows"].as_u64().unwrap_or(0) + 1;
                tally[ix].insert("rows".into(), json!(rows));
            }
        }
        for t in tally {
            let id = t.get("id").cloned();
            b.add("D1", id.as_ref(), t);
        }

        let d2_missing = unread(&[
            "vm_pools",
            "scheduler_pools",
            "vm_pool_members",
            "scheduler_pool_members",
        ]);
        if !d2_missing.is_empty() {
            b.skip(&["D2"], &format!("unread {}", d2_missing.join(",")));
        } else {
            b.mark("D2", "ok".into());
            let vpm = table("vm_pool_members").unwrap_or(&empty);
            let spm = table("scheduler_pool_members").unwrap_or(&empty);
            let mut member_count: HashMap<String, u64> = HashMap::new();
            for r in vpm {
                if has_vm(get(r, "vm_id")) {
                    *member_count.entry(s(get(r, "pool_id"))).or_default() += 1;
                }
            }
            for r in spm {
                if node_known(&s(get(r, "node_type")), get(r, "node_id")) {
                    *member_count.entry(s(get(r, "pool_id"))).or_default() += 1;
                }
            }
            let mut any_member: Vec<(String, Value)> = Vec::new();
            let mut any_seen: HashSet<String> = HashSet::new();
            for r in vpm.iter().chain(spm.iter()) {
                let k = s(get(r, "pool_id"));
                if any_seen.insert(k.clone()) {
                    any_member.push((k, get(r, "pool_id").cloned().unwrap_or(Value::Null)));
                }
            }
            let mut pools: Vec<(String, &Value)> = Vec::new();
            let mut pool_ix: HashMap<String, usize> = HashMap::new();
            for p in table("vm_pools")
                .unwrap_or(&empty)
                .iter()
                .chain(table("scheduler_pools").unwrap_or(&empty).iter())
            {
                let k = s(get(p, "id"));
                match pool_ix.get(&k) {
                    Some(&i) => pools[i].1 = p,
                    None => {
                        pool_ix.insert(k.clone(), pools.len());
                        pools.push((k, p));
                    }
                }
            }
            let bound_pools: HashSet<String> = table("api_key_pool_bindings")
                .unwrap_or(&empty)
                .iter()
                .map(|r| s(get(r, "pool_id")))
                .collect();
            for (k, p) in &pools {
                let n = member_count.get(k).copied().unwrap_or(0);
                let en = get(p, "enabled");
                let enabled = !(en == Some(&Value::Bool(false))
                    || en.and_then(Value::as_f64) == Some(0.0) && en.is_some_and(Value::is_number)
                    || en.and_then(Value::as_str) == Some("0"));
                if n == 0 || !enabled {
                    b.add(
                        "D2",
                        get(p, "id"),
                        detail(vec![
                            ("name", or_null(&[get(p, "name")])),
                            ("members", json!(n)),
                            ("orphan_members", json!(any_seen.contains(k) && n == 0)),
                            ("enabled", json!(enabled)),
                            ("api_key_bound", json!(bound_pools.contains(k))),
                        ]),
                    );
                }
            }
            for (k, raw) in &any_member {
                if !pool_ix.contains_key(k) {
                    b.add(
                        "D2",
                        Some(raw),
                        detail(vec![
                            ("members", json!(member_count.get(k).copied().unwrap_or(0))),
                            ("kind", json!("pool_missing")),
                        ]),
                    );
                }
            }
        }

        if let Some(rows) = table("vms") {
            b.mark("E1", "ok".into());
            let db_ids: HashSet<String> = rows.iter().map(|r| s(get(r, "id"))).collect();
            for r in rows {
                if !has_vm(get(r, "id")) {
                    b.add(
                        "E1",
                        get(r, "id"),
                        detail(vec![
                            ("kind", json!("db_row_without_file")),
                            ("status", or_null(&[get(r, "status")])),
                            ("email", or_null(&[get(r, "email")])),
                            ("risk", json!("重启 reconcile 会把它复活")),
                        ]),
                    );
                }
            }
            for vm in vms {
                if !db_ids.contains(&s(get(vm, "id"))) {
                    b.add(
                        "E1",
                        get(vm, "id"),
                        detail(vec![("kind", json!("file_without_db_row"))]),
                    );
                }
            }
        } else {
            b.skip(&["E1"], "vms not read");
        }
    } else {
        b.skip(&["D1", "D2", "E1"], "no db");
    }

    // ---- D3 tags / test schedule / active pointer
    if db.is_some_and(|d| js::truthy(d.get("settings"))) {
        b.mark("D3", "ok".into());
        if let Some(tags) = snap.get("supplierTags").and_then(Value::as_object) {
            for (key, supplier) in tags {
                let Some((kind, id)) = key.split_once(':') else {
                    continue;
                };
                if !(kind == "vm" || kind == "gemini") || id.is_empty() || id.contains('\n') {
                    continue;
                }
                let orphan = if kind == "vm" {
                    !vm_by_id.contains_key(id)
                } else {
                    gemini_envs.is_some() && !gemini_ids.contains(id)
                };
                if orphan {
                    b.add(
                        "D3",
                        Some(&json!(id)),
                        detail(vec![
                            ("kind", json!(format!("supplier_tag:{kind}"))),
                            ("supplier", supplier.clone()),
                            ("supplier_owned", json!(true)),
                        ]),
                    );
                }
            }
        }
        for id in arr(snap.get("testSchedules")).unwrap_or(&empty) {
            if !has_vm(Some(id)) {
                b.add(
                    "D3",
                    Some(id),
                    detail(vec![("kind", json!("test_schedule"))]),
                );
            }
        }
        if let Some(active) = snap.get("activeVm").and_then(Value::as_object) {
            for (place, id) in active {
                if js::truthy(Some(id)) && !has_vm(Some(id)) {
                    b.add(
                        "D3",
                        Some(id),
                        detail(vec![("kind", json!(format!("active_vm:{place}")))]),
                    );
                }
            }
        }
        if let Some(prefs) = path(snap, &["gemini", "prefs"]).and_then(Value::as_object) {
            for (id, pref) in prefs {
                if gemini_envs.is_some()
                    && !gemini_ids.contains(id)
                    && js::truthy(Some(pref))
                    && has_keys(Some(pref))
                {
                    b.add(
                        "D3",
                        Some(&json!(id)),
                        detail(vec![("kind", json!("gemini_slot_prefs"))]),
                    );
                }
            }
        }
    } else {
        b.skip(&["D3"], "settings not read");
    }

    // ---- F1 / F2 slot health
    let mut dead: Vec<Value> = Vec::new();
    b.mark("F1", "ok".into());
    b.mark("F2", "ok".into());
    let mut last_used: HashMap<String, Value> = HashMap::new();
    for a in table("accounts").unwrap_or(&empty) {
        if js::truthy(get(a, "vm_id")) {
            last_used.insert(s(get(a, "vm_id")), or_null(&[get(a, "last_used_at")]));
        }
    }
    let mut pools_of: HashMap<String, Vec<Value>> = HashMap::new();
    for r in table("vm_pool_members").unwrap_or(&empty) {
        pools_of
            .entry(s(get(r, "vm_id")))
            .or_default()
            .push(get(r, "pool_id").cloned().unwrap_or(Value::Null));
    }
    let supplier_of =
        |key: String| -> Value { or_null(&[snap.get("supplierTags").and_then(|t| t.get(&key))]) };
    struct Health<'a> {
        base: Map<String, Value>,
        vm: Option<&'a Value>,
        reason: Option<String>,
        since: Option<f64>,
        auto_stopped: bool,
        other: Option<&'static str>,
        extra: Vec<(&'static str, Value)>,
    }
    let mut health: Vec<Health> = Vec::new();
    for vm in vms {
        let id = s(get(vm, "id"));
        let provider = vm_provider(vm);
        let base = slot_summary(
            vm,
            vec![
                ("provider", json!(provider)),
                (
                    "pools",
                    json!(pools_of.get(&id).cloned().unwrap_or_default()),
                ),
                (
                    "proxy_id",
                    or_null(&[path(vm, &["proxy", "id"]), get(vm, "proxy_id")]),
                ),
                (
                    "last_used_at",
                    last_used
                        .get(&id)
                        .filter(|v| js::truthy(Some(v)))
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                ("supplier", supplier_of(format!("vm:{id}"))),
            ],
        );
        let reason = s(path(vm, &["unschedulable", "reason"]));
        health.push(Health {
            base,
            vm: Some(vm),
            reason: (!reason.is_empty()).then_some(reason),
            since: ms(path(vm, &["unschedulable", "at"]))
                .or_else(|| ms(path(vm, &["auto_stop", "detected_at"]))),
            auto_stopped: path(vm, &["auto_stop", "state"]).and_then(Value::as_str)
                == Some("completed"),
            other: None,
            extra: vec![
                ("refresh_error", {
                    let r = s(js::or(&[
                        path(vm, &["claude", "refresh_error"]),
                        get(vm, "refresh_error"),
                    ]));
                    if r.is_empty() { Value::Null } else { json!(r) }
                }),
                ("auto_stop", or_null(&[path(vm, &["auto_stop", "state"])])),
                (
                    "schedule_off",
                    json!(get(vm, "schedule_off") == Some(&Value::Bool(true))),
                ),
            ],
        });
    }
    if gemini_envs.is_none() {
        b.mark("F2_gemini", "skipped: gemini environments not read".into());
    }
    let no_pref = Value::Object(Map::new());
    for e in gemini_envs.unwrap_or(&empty) {
        let id = s(get(e, "id"));
        let pref = path(snap, &["gemini", "prefs"])
            .and_then(|p| p.get(&id))
            .filter(|v| js::truthy(Some(v)))
            .unwrap_or(&no_pref);
        let account_state = {
            let a = s(path(e, &["account", "state"]));
            (!a.is_empty()).then_some(a)
        };
        let mut base = slot_summary(
            e,
            vec![
                ("provider", json!("gemini")),
                ("proxy_id", or_null(&[get(e, "proxy_id")])),
            ],
        );
        base.insert(
            "email".into(),
            or_null(&[
                get(e, "email"),
                path(e, &["account", "email"]),
                path(e, &["account", "principal_email"]),
            ]),
        );
        base.insert(
            "slot_code".into(),
            or_null(&[get(pref, "slot_code"), get(e, "slot_code")]),
        );
        let reason = s(js::or(&[
            path(pref, &["unschedulable", "reason"]),
            get(e, "unschedulable_reason"),
            path(e, &["unschedulable", "reason"]),
        ]));
        let auto_stop = js::or(&[get(e, "auto_stop"), get(pref, "auto_stop")]);
        health.push(Health {
            base,
            vm: None,
            reason: (!reason.is_empty()).then_some(reason),
            since: ms(path(pref, &["unschedulable", "at"])).or_else(|| ms(get(e, "updated_at"))),
            auto_stopped: js::at(auto_stop, "state").and_then(Value::as_str) == Some("completed"),
            other: (s(get(e, "status")) == "disabled" && account_state.as_deref() == Some("error"))
                .then_some("disabled_account_error"),
            extra: vec![
                ("supplier", supplier_of(format!("gemini:{id}"))),
                (
                    "account_state",
                    account_state.map_or(Value::Null, Value::String),
                ),
            ],
        });
    }
    for h in health {
        let Health {
            base,
            vm,
            reason,
            since,
            auto_stopped,
            other,
            extra,
        } = h;
        let created = vm.and_then(|v| ms(get(v, "created_at")));
        let stale = created.is_some_and(|c| now - c > 2.0 * HOUR);
        let age_hours = || json!(js::num(js::round((now - created.unwrap_or(now)) / HOUR)));
        let id = base.get("id").cloned();
        if let Some(vm) = vm
            && stale
            && !vm_has_credential(vm)
        {
            let mut d = base.clone();
            d.insert("kind".into(), json!("no_credential"));
            d.insert("age_hours".into(), age_hours());
            b.add("F1", get(vm, "id"), d);
            continue;
        }
        let provider = base
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if let Some(vm) = vm
            && stale
            && provider == "anthropic"
            && !js::truthy(base.get("proxy_id"))
        {
            let mut d = base.clone();
            d.insert("kind".into(), json!("no_proxy"));
            d.insert("age_hours".into(), age_hours());
            b.add("F1", get(vm, "id"), d);
        }
        let Some(cls) = death_class(
            &provider,
            reason.as_deref(),
            auto_stopped,
            since,
            now,
            other,
        ) else {
            continue;
        };
        let mut entry = base;
        for (k, v) in extra {
            entry.insert(k.into(), v);
        }
        entry.insert("class".into(), json!(cls));
        entry.insert("reason".into(), reason.map_or(Value::Null, Value::String));
        let since = since.filter(|t| *t != 0.0 && !t.is_nan());
        entry.insert(
            "since".into(),
            since.map_or(Value::Null, |t| json!(js::iso(t))),
        );
        entry.insert(
            "days".into(),
            since.map_or(Value::Null, |t| {
                js::num(js::round((now - t) / DAY * 10.0) / 10.0)
            }),
        );
        dead.push(Value::Object(entry.clone()));
        b.add("F2", id.as_ref(), entry);
    }

    let summary = summarize(&b.items);
    let mut dead_by_class = Map::new();
    for d in &dead {
        let k = format!("{}:{}", s(d.get("provider")), s(d.get("class")));
        let n = dead_by_class.get(&k).and_then(Value::as_u64).unwrap_or(0) + 1;
        dead_by_class.insert(k, json!(n));
    }
    let hosts_total = hosts.map_or(Value::Null, |hs| {
        Value::Array(
            hs.iter()
                .map(|h| {
                    let mut m = Map::new();
                    put(&mut m, "id", get(h, "id"));
                    m.insert(
                        "containers".into(),
                        arr(get(h, "containers")).map_or(Value::Null, |c| json!(c.len())),
                    );
                    m.insert("error".into(), or_null(&[get(h, "error")]));
                    Value::Object(m)
                })
                .collect(),
        )
    });
    let mut out = Map::new();
    out.insert("version".into(), json!(INVENTORY_VERSION));
    out.insert("generated_at".into(), json!(js::iso(now)));
    out.insert(
        "totals".into(),
        json!({
            "vms": vms.len(),
            "gemini_environments": gemini_envs.map_or(Value::Null, |e| json!(e.len())),
            "proxies": proxies.map_or(Value::Null, |p| json!(p.len())),
            "hosts": hosts_total,
        }),
    );
    out.insert("coverage".into(), Value::Object(b.coverage));
    out.insert("not_covered".into(), Value::Object(not_covered()));
    out.insert("summary".into(), Value::Object(summary));
    out.insert("dead_by_class".into(), Value::Object(dead_by_class));
    out.insert("items".into(), Value::Array(b.items));
    out.insert("dead".into(), Value::Array(dead));
    Value::Object(out)
}

/// `summary[it.check]++` in first-appearance order.
pub fn summarize(items: &[Value]) -> Map<String, Value> {
    let mut summary = Map::new();
    for it in items {
        let k = s(it.get("check"));
        let n = summary.get(&k).and_then(Value::as_u64).unwrap_or(0) + 1;
        summary.insert(k, json!(n));
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Golden parity with Node `buildInventory(snapshot, { now })` (legacy
    /// `node/src/lib/vm/slot-inventory.mjs`): the fixture snapshot exercises every check and
    /// skip branch, and the expected report was produced by running the Node function itself.
    #[test]
    fn build_inventory_matches_node_golden_report() {
        let snap: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/slot_inventory_snapshot.json"
        ))
        .unwrap();
        let want: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/slot_inventory_expected.json"
        ))
        .unwrap();
        let now = want["now"].as_i64().unwrap();
        for (case, expected) in want["cases"].as_object().unwrap() {
            let input = &snap[case];
            let got = build_inventory(input, now, false);
            let got_s = serde_json::to_string_pretty(&got).unwrap();
            let want_s = serde_json::to_string_pretty(expected).unwrap();
            assert_eq!(
                got_s, want_s,
                "case {case} diverged from Node buildInventory"
            );
        }
    }
}
