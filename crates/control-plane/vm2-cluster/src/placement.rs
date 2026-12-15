//! Where a new slot goes (`cluster/auto-placement.mjs`) and the node image naming the
//! placement checks use. Pure decisions, proven by goldens against Node.
//!
//! Headroom is booked, not sampled: each placed slot books the memory limit the capacity
//! reconciler will raise it to, against `mem_total × max_commit_ratio`; live figures only veto
//! (MemAvailable below `min_free_memory`, load1 per core above `max_load_per_core`).
//! Candidates rank by usable room as a share of capacity, then absolute usable room, then
//! local first. Placements in flight are held in a ledger so concurrent creates see each
//! other.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use vm2_slot::capacity::{
    memory_mib, resources_for_slots, slot_capacity_config, slot_creation_limits, slot_memory,
    slot_plan_of,
};
use vm2_slot::engine::CragOpts;
use vm2_slot::env::SlotEnv;
use vm2_slot::kind::{RuntimeKind, is_codex_vm, is_kvm_runtime, runtime_kind};

use crate::js::to_js;

pub const LOCAL_PLACEMENT: &str = "local";
pub const MAX_COMMIT_RATIO_LIMIT: f64 = 3.0;
const MIB: f64 = 1024.0 * 1024.0;

/// `normalizeAutoPlacement(raw)`.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoPlacement {
    pub enabled: bool,
    pub include_local: bool,
    pub nodes: Option<Vec<String>>,
    pub exclude_nodes: Vec<String>,
    pub max_commit_ratio: f64,
    pub min_free_memory: String,
    pub max_load_per_core: f64,
    pub slot_reserve_memory: Option<String>,
    pub on_full: String,
}

impl AutoPlacement {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled, "include_local": self.include_local, "nodes": self.nodes,
            "exclude_nodes": self.exclude_nodes, "max_commit_ratio": self.max_commit_ratio,
            "min_free_memory": self.min_free_memory, "max_load_per_core": self.max_load_per_core,
            "slot_reserve_memory": self.slot_reserve_memory, "on_full": self.on_full,
        })
    }
}

fn ratio_in(v: Option<&Value>, lo: f64, hi: f64) -> Option<f64> {
    v.and_then(Value::as_f64)
        .filter(|x| x.is_finite() && *x > lo && *x <= hi)
}

fn mem_ok(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| memory_mib(s) > 0.0)
        .map(|s| crate::ssh::text::js_trim(s).to_lowercase())
}

fn id_list(v: Option<&Value>) -> Option<Vec<String>> {
    let a = v?.as_array()?;
    let mut out: Vec<String> = Vec::new();
    for x in a {
        let s = match x {
            Value::Null => String::new(),
            Value::Bool(false) => String::new(),
            Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
            Value::String(s) => s.clone(),
            other => crate::manager::js_string(other),
        };
        let s = crate::ssh::text::js_trim(&s).to_string();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    Some(out)
}

pub fn normalize_auto_placement(raw: Option<&Value>) -> AutoPlacement {
    let empty = Map::new();
    let src = raw.and_then(Value::as_object).unwrap_or(&empty);
    let g = |k: &str| src.get(k);
    AutoPlacement {
        enabled: g("enabled") == Some(&Value::Bool(true)),
        include_local: g("include_local") != Some(&Value::Bool(false)),
        nodes: id_list(g("nodes")),
        exclude_nodes: id_list(g("exclude_nodes")).unwrap_or_default(),
        max_commit_ratio: ratio_in(g("max_commit_ratio"), 0.0, MAX_COMMIT_RATIO_LIMIT)
            .unwrap_or(0.85),
        min_free_memory: mem_ok(g("min_free_memory")).unwrap_or_else(|| "2g".into()),
        max_load_per_core: ratio_in(g("max_load_per_core"), 0.0, 64.0).unwrap_or(0.8),
        slot_reserve_memory: mem_ok(g("slot_reserve_memory")),
        on_full: if g("on_full").and_then(Value::as_str) == Some("reject") {
            "reject"
        } else {
            "local"
        }
        .into(),
    }
}

/// `requestedPlacement(body, policy)` → `("node", id)`, `("local", _)` or `("auto", _)`.
pub fn requested_placement(body: &Value, policy: &AutoPlacement) -> (String, Option<String>) {
    if let Some(n) = body.get("node_id").filter(|v| num_truthy(v)) {
        return ("node".into(), Some(crate::manager::js_string(n)));
    }
    let asked = body
        .get("placement")
        .and_then(Value::as_str)
        .map(|s| crate::ssh::text::js_trim(s).to_lowercase())
        .unwrap_or_default();
    if asked == LOCAL_PLACEMENT {
        return (LOCAL_PLACEMENT.into(), None);
    }
    if asked == "auto" || (asked.is_empty() && policy.enabled) {
        return ("auto".into(), None);
    }
    (LOCAL_PLACEMENT.into(), None)
}

/// `bookedMiB(vm, routing, policy)`.
pub fn booked_mib(vm: &Value, routing: &Value, policy: &AutoPlacement, env: &SlotEnv) -> f64 {
    let jv = to_js(vm);
    let jr = to_js(routing);
    if runtime_kind(&jv) == RuntimeKind::Host {
        return 0.0;
    }
    let limit = memory_mib(&slot_memory(&jv, &jr));
    let reserve = policy
        .slot_reserve_memory
        .as_deref()
        .map_or(0.0, memory_mib);
    let capacity = slot_capacity_config(&jr, None, &CragOpts::none(), env);
    if !capacity.enabled || is_codex_vm(&jv) || is_kvm_runtime(&jv) {
        return limit.max(reserve);
    }
    if slot_plan_of(&jv) == "default" {
        let top = capacity
            .plans
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let largest = memory_mib(&resources_for_slots(top, &capacity).0);
        return limit.max(if reserve > 0.0 { reserve } else { largest });
    }
    limit.max(memory_mib(
        &slot_creation_limits(&jv, &jr, &CragOpts::none(), env).memory,
    ))
}

/// `bookedByMachine(vms, routing, policy)`.
pub fn booked_by_machine(
    vms: &[Value],
    routing: &Value,
    policy: &AutoPlacement,
    env: &SlotEnv,
) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for vm in vms {
        let key = match vm.get("node_id") {
            Some(v) if num_truthy(v) => crate::manager::js_string(v),
            _ => LOCAL_PLACEMENT.to_string(),
        };
        *out.entry(key).or_insert(0.0) += booked_mib(vm, routing, policy, env);
    }
    out
}

/// One machine a slot may go to.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub local: bool,
    pub skip: Option<String>,
    pub host: Option<Value>,
}

/// `placementCandidates({ nodes, localHost, policy })`; `nodes` are manager views.
pub fn placement_candidates(
    nodes: &[Value],
    local_host: Option<&Value>,
    policy: &AutoPlacement,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    if policy.include_local {
        if let Some(h) = local_host {
            out.push(Candidate {
                id: LOCAL_PLACEMENT.into(),
                local: true,
                skip: None,
                host: Some(h.clone()),
            });
        }
    }
    for n in nodes {
        let Some(id) = n
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if policy.exclude_nodes.iter().any(|x| x == id) {
            continue;
        }
        if let Some(allow) = &policy.nodes {
            if !allow.iter().any(|x| x == id) {
                continue;
            }
        }
        let skip = node_skip_reason(n);
        out.push(Candidate {
            id: id.into(),
            local: false,
            host: if skip.is_none() {
                n.pointer("/health/host").cloned()
            } else {
                None
            },
            skip,
        });
    }
    out
}

fn node_skip_reason(n: &Value) -> Option<String> {
    if n.pointer("/link/state").and_then(Value::as_str) != Some("ready") {
        return Some("link_not_ready".into());
    }
    if let Some(p) = n
        .get("platform")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
    {
        if p != "linux" {
            return Some("not_linux".into());
        }
    }
    if n.pointer("/health/docker/ok") != Some(&Value::Bool(true)) {
        return Some("docker_unavailable".into());
    }
    if n.pointer("/health/host/mem_total")
        .is_none_or(|v| !crate::placement::num_truthy(v))
    {
        return Some("no_host_facts".into());
    }
    None
}

pub(crate) fn num_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn f(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

fn round2(x: f64) -> f64 {
    crate::ssh::backoff::js_round(x * 100.0) / 100.0
}

/// `rankPlacement({ candidates, booked, needMiB, policy })` → (rows, eligible order).
pub fn rank_placement(
    candidates: &[Candidate],
    booked: &BTreeMap<String, f64>,
    need_mib: f64,
    policy: &AutoPlacement,
) -> (Vec<Value>, Vec<Value>) {
    let min_free = memory_mib(&policy.min_free_memory);
    let rows: Vec<Value> = candidates
        .iter()
        .map(|c| {
            if let Some(skip) = &c.skip {
                return json!({"id": c.id, "local": c.local, "eligible": false, "reason": skip});
            }
            let host = c.host.clone().unwrap_or(Value::Null);
            let mem_total = f(host.get("mem_total"));
            let total_mib = (mem_total / MIB).floor();
            let avail_mib = ((mem_total - f(host.get("mem_used"))).max(0.0) / MIB).floor();
            let capacity_mib = (total_mib * policy.max_commit_ratio).floor();
            let booked_mib = booked.get(&c.id).copied().unwrap_or(0.0);
            let headroom = capacity_mib - booked_mib;
            let cpus = f(host.get("cpu_count"));
            let lpc = if cpus > 0.0 { f(host.get("load1")) / cpus } else { 0.0 };
            let (eligible, reason) = if headroom < need_mib {
                (false, json!("memory_booked"))
            } else if avail_mib - need_mib < min_free {
                (false, json!("memory_available"))
            } else if lpc > policy.max_load_per_core {
                (false, json!("cpu_load"))
            } else {
                (true, Value::Null)
            };
            let usable = headroom.min(avail_mib - min_free);
            let score = if capacity_mib > 0.0 { (usable - need_mib) / capacity_mib } else { -1.0 };
            json!({
                "id": c.id, "local": c.local, "capacity_mib": capacity_mib, "booked_mib": booked_mib,
                "headroom_mib": headroom, "available_mib": avail_mib, "load_per_core": round2(lpc),
                "eligible": eligible, "reason": reason, "usable_mib": usable, "score": score,
            })
        })
        .collect();
    let mut order: Vec<Value> = rows
        .iter()
        .filter(|r| r["eligible"] == json!(true))
        .cloned()
        .collect();
    // Array.prototype.sort is stable; comparator: score desc, usable desc, local first.
    order.sort_by(|a, b| {
        let k = |r: &Value, key: &str| r[key].as_f64().unwrap_or(0.0);
        let c1 = k(b, "score") - k(a, "score");
        let c2 = k(b, "usable_mib") - k(a, "usable_mib");
        let c3 = f64::from(u8::from(b["local"] == json!(true)))
            - f64::from(u8::from(a["local"] == json!(true)));
        let v = if c1 != 0.0 && !c1.is_nan() {
            c1
        } else if c2 != 0.0 && !c2.is_nan() {
            c2
        } else {
            c3
        };
        v.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    (rows, order)
}

/// In-flight bookings (`createPlacementLedger({ ttlMs })`).
pub struct PlacementLedger {
    ttl_ms: i64,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pending: Mutex<BTreeMap<u64, (String, f64, i64)>>,
    next: Mutex<u64>,
}

/// A hold; `release()` frees it, `start_expiry()` lets an unreleased one lapse after the TTL.
pub struct Hold {
    ledger: Arc<PlacementLedger>,
    token: u64,
}

impl Hold {
    pub fn release(&self) {
        self.ledger.pending.lock().remove(&self.token);
    }
    pub fn start_expiry(&self) {
        let until = (self.ledger.now)() + self.ledger.ttl_ms;
        if let Some(e) = self.ledger.pending.lock().get_mut(&self.token) {
            e.2 = until;
        }
    }
}

impl PlacementLedger {
    pub fn new(ttl_ms: i64, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            ttl_ms,
            now,
            pending: Mutex::new(BTreeMap::new()),
            next: Mutex::new(0),
        })
    }

    pub fn snapshot(&self) -> BTreeMap<String, f64> {
        let t = (self.now)();
        let mut g = self.pending.lock();
        g.retain(|_, e| e.2 > t);
        let mut out = BTreeMap::new();
        for (m, mib, _) in g.values() {
            *out.entry(m.clone()).or_insert(0.0) += mib;
        }
        out
    }

    pub fn hold(self: &Arc<Self>, machine: &str, mib: f64) -> Hold {
        let token = {
            let mut n = self.next.lock();
            *n += 1;
            *n
        };
        self.pending
            .lock()
            .insert(token, (machine.to_string(), mib, i64::MAX));
        Hold {
            ledger: self.clone(),
            token,
        }
    }
}

/// `pickPlacement(...)` outcome.
pub enum Picked {
    Chosen {
        node_id: Option<String>,
        hold: Hold,
        report: Value,
    },
    Rejected {
        status: u16,
        code: String,
        message: String,
        report: Value,
    },
}

/// `pickPlacement({ vm, vms, routing, policy, nodes, localHost, preflight, ledger })`.
#[allow(clippy::too_many_arguments)]
pub async fn pick_placement<F, Fut>(
    vm: &Value,
    vms: &dyn Fn() -> Vec<Value>,
    routing: &Value,
    policy: &AutoPlacement,
    nodes: &[Value],
    local_host: Option<&Value>,
    preflight: F,
    ledger: &Arc<PlacementLedger>,
    env: &SlotEnv,
) -> Picked
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<(bool, Value), String>>,
{
    let need = booked_mib(vm, routing, policy, env);
    let candidates = placement_candidates(nodes, local_host, policy);
    let mut report = json!({"mode": "auto", "need_mib": need, "candidates": [], "chosen": null, "fallback": false});
    let mut failed: BTreeMap<String, Value> = BTreeMap::new();
    loop {
        let mut booked = booked_by_machine(&vms(), routing, policy, env);
        for (m, mib) in ledger.snapshot() {
            *booked.entry(m).or_insert(0.0) += mib;
        }
        let (mut rows, order) = rank_placement(&candidates, &booked, need, policy);
        for row in rows.iter_mut() {
            let id = row["id"].as_str().unwrap_or("").to_string();
            if let Some(checks) = failed.get(&id) {
                row["eligible"] = json!(false);
                row["reason"] = json!("preflight_failed");
                row["checks"] = checks.clone();
            }
        }
        report["candidates"] = Value::Array(rows);
        let Some(row) = order
            .into_iter()
            .find(|r| !failed.contains_key(r["id"].as_str().unwrap_or("")))
        else {
            break;
        };
        let id = row["id"].as_str().unwrap_or("").to_string();
        let local = row["local"] == json!(true);
        let hold = ledger.hold(&id, need);
        if !local {
            let checked = match preflight(id.clone()).await {
                Ok(c) => c,
                Err(msg) => (
                    false,
                    json!([{"id": "preflight", "ok": false, "message": msg}]),
                ),
            };
            if !checked.0 {
                hold.release();
                failed.insert(
                    id,
                    if checked.1.is_null() {
                        json!([])
                    } else {
                        checked.1
                    },
                );
                continue;
            }
        }
        report["chosen"] = json!(id);
        hold.start_expiry();
        return Picked::Chosen {
            node_id: (!local).then_some(id),
            hold,
            report,
        };
    }
    if policy.on_full == "reject" {
        return Picked::Rejected {
            status: 409,
            code: "placement_no_capacity".into(),
            message: "没有内存或负载余量足够的机器可放新槽位".into(),
            report,
        };
    }
    report["chosen"] = json!(LOCAL_PLACEMENT);
    report["fallback"] = json!(true);
    let hold = ledger.hold(LOCAL_PLACEMENT, need);
    hold.start_expiry();
    Picked::Chosen {
        node_id: None,
        hold,
        report,
    }
}

/// `parseMemoryBytes(value)` (`placement.mjs:125`).
pub fn parse_memory_bytes(value: &str) -> f64 {
    let t = crate::ssh::text::js_trim(value);
    let lower = t.to_lowercase();
    let body = lower.strip_suffix('b').unwrap_or(&lower);
    let (num, mult) = match body.chars().last() {
        Some('k') => (&body[..body.len() - 1], 1024.0),
        Some('m') => (&body[..body.len() - 1], 1024.0 * 1024.0),
        Some('g') => (&body[..body.len() - 1], 1024.0 * 1024.0 * 1024.0),
        _ => (body, 1.0),
    };
    let num = num.trim_end();
    let valid = !num.is_empty()
        && num.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && num.matches('.').count() <= 1
        && !num.ends_with('.');
    if !valid {
        return 0.0;
    }
    crate::ssh::backoff::js_round(num.parse::<f64>().unwrap_or(0.0) * mult)
}
