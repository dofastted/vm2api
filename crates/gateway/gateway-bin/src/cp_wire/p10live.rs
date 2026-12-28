//! P10 live panel ports (quota, scheduler snapshot & real Codex seats, pool live, dashboard facts,
//! live slot list inputs, usage probe, and OAuth worker), ported from `vm2d/src/wire/p10live.rs`
//! onto `kin-gateway`'s shared `SchedulerEngine`, `HostPlane`, `SlotPlane`, and `HostMemoryPressure`.
//!
//! Key adaptations for `vm2api`:
//! - [`seat_snapshot`] and [`pool_scheduler_snapshot`] populate BOTH `seats` (`claude_vm`) AND
//!   real `codex_seats` (`codex_vm`) from the live scheduler snapshot (never hardcoded `{}`);
//! - [`ProcessAccountQuota`] sums Claude + Codex inflight counts from `SchedulerEngine`;
//! - [`ProcessDashboardFacts`] reports real `HostMemoryPressure` state in `host_stats()`;
//! - Zero `vm2-dataplane` imports and zero `#[cfg(test)]` blocks.

use async_trait::async_trait;
use scheduler_core::SchedulerEngine;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::cp_wire::host::HostPlane;
use crate::cp_wire::p6r::P6Runtime;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use vm2_panel::handlers::slots::quota::{
    GATE_OPEN, apply_vm_quota_policy, effective_rate_window, gate_zone, list_quota_from_headers,
    official_window, quota_from_account, quota_gate_of, resolve_tier_policy, vm_quota_override_of,
};
use vm2_slotjobs::host_memory::HostMemoryPressure;
use vm2_store::jscompat_local::{number_value, to_js_string, to_number, truthy};

const WINDOW_5H_MS: f64 = 5.0 * 3_600_000.0;
const WINDOW_7D_MS: f64 = 7.0 * 24.0 * 3_600_000.0;

fn now_ms() -> f64 {
    vm2_jscompat::time::now_millis() as f64
}

fn n(x: f64) -> Value {
    number_value(x)
}

fn num0(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => {
            let r = to_number(x);
            if r.is_nan() { 0.0 } else { r }
        }
        _ => 0.0,
    }
}

fn nn(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

fn put_some(o: &mut Map<String, Value>, k: &str, v: Option<&Value>) {
    if let Some(v) = v {
        o.insert(k.into(), v.clone());
    }
}

fn slot_record(vm_store: &vm2_slot::vm_file::VmStore, id: &str) -> Option<Value> {
    vm_store.read(id).ok().flatten().map(|o| {
        vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(o))
    })
}

// ------------------------------------------------------------------------------ boot routing

/// Normalize boot-time routing document defaults (`official_cc`, `health_probe`, `usage_probe`,
/// `warmup`, `crag_zombie_guard`, `dead_slot_reap`, `notify`, `tiers`, `concurrency`, `quota`).
pub fn apply_boot_routing_defaults(doc: &mut Value) {
    use vm2_panel::routing::config as rc;
    let Value::Object(root) = doc else {
        return;
    };
    if root.get("official_cc").is_some_and(truthy) {
        let v = rc::normalize_official_cc(root.get("official_cc"));
        root.insert("official_cc".into(), v);
    }
    let v = rc::normalize_health_probe(root.get("health_probe"));
    root.insert("health_probe".into(), v);
    let v = rc::normalize_usage_probe(root.get("usage_probe"));
    root.insert("usage_probe".into(), v);
    let v = rc::normalize_warmup(root.get("warmup"));
    root.insert("warmup".into(), v);
    let v = rc::normalize_crag_zombie_guard(root.get("crag_zombie_guard"));
    root.insert("crag_zombie_guard".into(), v);
    let v =
        vm2_core::routing::normalize::normalize_dead_slot_reap_config(root.get("dead_slot_reap"));
    root.insert("dead_slot_reap".into(), v);
    let v = rc::normalize_notify(root.get("notify"));
    root.insert("notify".into(), v);
    let tiers = rc::normalize_tiers(root.get("tiers"));
    let def = tiers.get("default").cloned().unwrap_or_else(|| json!({}));
    root.insert("tiers".into(), tiers);
    let pick = |a: &str, b: Option<&str>, fallback: f64| -> Value {
        let v = nn(def.get(a)).or_else(|| b.and_then(|b| nn(def.get(b))));
        n(v.map_or(fallback, to_number))
    };
    let mut conc = root
        .get("concurrency")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let key_conc = nn(def.get("max_concurrency"))
        .or_else(|| nn(conc.get("default_key_concurrency")))
        .map_or(2.0, to_number);
    conc.insert(
        "default_max_per_account".into(),
        pick("max_concurrency", None, 2.0),
    );
    conc.insert("default_key_concurrency".into(), n(key_conc));
    conc.insert("default_max_rpm".into(), pick("max_rpm", None, 0.0));
    root.insert("concurrency".into(), Value::Object(conc));
    let mut quota = root
        .get("quota")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    quota.insert(
        "safety_ratio".into(),
        pick("limit_5h", Some("safety_ratio"), 0.85),
    );
    quota.insert(
        "weekly_safety_ratio".into(),
        pick("limit_7d", Some("weekly_safety_ratio"), 0.8),
    );
    quota.insert("warn_ratio".into(), pick("warn_ratio", None, 0.75));
    root.insert("quota".into(), Value::Object(quota));
}

// ------------------------------------------------------------------------------ account quota

/// `accountQuota` as the P10 routes read it.
pub struct ProcessAccountQuota {
    pub rt: Arc<P6Runtime>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
}

fn apply_effective_windows(unified: &Value, now: f64, last_used: &Value) -> Map<String, Value> {
    let mut out = unified.as_object().cloned().unwrap_or_default();
    let u = Some(unified);
    let p5 = official_window(u, "5h");
    let p7 = official_window(u, "7d");
    let src = unified
        .get("source")
        .filter(|s| truthy(s))
        .map(to_js_string);
    let lu = (!last_used.is_null()).then_some(last_used);
    for (k, w, dur) in [("5h", p5, WINDOW_5H_MS), ("7d", p7, WINDOW_7D_MS)] {
        // A seeded account carries an active zero placeholder until the first observation.
        if !unified["official"][k].is_object()
            && !unified["headers"][k].is_object()
            && w["utilization"] == 0
            && w["reset"].is_null()
            && w["status"] == "active"
            && !unified["source"].as_str().is_some_and(|s| {
                matches!(s, "vm-oauth-usage" | "official-cc-usage") && unified[k].is_object()
            })
        {
            out.remove(k);
            continue;
        }
        let eff = effective_rate_window(&w, now, lu, src.as_deref(), dur);
        let mut m = w.as_object().cloned().unwrap_or_default();
        if let Value::Object(e) = eff {
            m.extend(e);
        }
        out.insert(k.into(), Value::Object(m));
    }
    out
}

pub fn format_snapshot(
    tiers_raw: Option<&Value>,
    rows: &[Map<String, Value>],
    last_used: &dyn Fn(&str) -> Option<f64>,
    inflight: &dyn Fn(&Map<String, Value>) -> f64,
    now: f64,
) -> Value {
    let tiers = vm2_panel::routing::config::normalize_tiers(tiers_raw);
    let def = tiers.get("default").cloned().unwrap_or_else(|| json!({}));
    let accounts: Vec<Value> = rows
        .iter()
        .map(|a| {
            let id = a.get("account_id").map(to_js_string).unwrap_or_default();
            format_account(a, last_used(&id), inflight(a), now)
        })
        .collect();
    let mut o = Map::new();
    o.insert(
        "safety_ratio".into(),
        nn(def.get("limit_5h"))
            .or_else(|| nn(def.get("safety_ratio")))
            .cloned()
            .unwrap_or(json!(0.85)),
    );
    o.insert(
        "weekly_safety_ratio".into(),
        nn(def.get("limit_7d"))
            .or_else(|| nn(def.get("weekly_safety_ratio")))
            .cloned()
            .unwrap_or(json!(0.8)),
    );
    o.insert("tiers".into(), tiers);
    o.insert("accounts".into(), Value::Array(accounts));
    Value::Object(o)
}

pub fn format_account(
    a: &Map<String, Value>,
    last_used_ms: Option<f64>,
    inflight: f64,
    now: f64,
) -> Value {
    let last_used = match last_used_ms.filter(|v| *v > 0.0 && v.is_finite()) {
        Some(v) => n(v),
        None => Value::Null,
    };
    let empty = json!({});
    let unified = a.get("unified").filter(|u| u.is_object()).unwrap_or(&empty);
    let mut official = apply_effective_windows(unified, now, &last_used);
    let listed = list_quota_from_headers(Some(unified), now);
    for k in ["5h", "7d"] {
        let use_listed = nn(listed.get(format!("utilization_{k}"))).is_some()
            || listed.get(format!("status_{k}")).is_some_and(truthy);
        if use_listed {
            official.insert(k.into(), listed.get(k).cloned().unwrap_or(Value::Null));
        }
    }
    let mut o = Map::new();
    for k in ["account_id", "vm_id", "email", "org_uuid"] {
        put_some(&mut o, k, a.get(k));
    }
    o.insert("inflight".into(), n(inflight));
    put_some(&mut o, "max_concurrency", a.get("max_concurrency"));
    o.insert("rpm".into(), json!(0));
    o.insert(
        "max_rpm".into(),
        nn(a.get("max_rpm")).cloned().unwrap_or(json!(0)),
    );
    o.insert("rpm_reset_at".into(), Value::Null);
    for k in ["requests", "tokens_in", "tokens_out"] {
        put_some(&mut o, k, a.get(k));
    }
    for k in ["cache_read_tokens", "cache_creation_tokens"] {
        o.insert(
            k.into(),
            a.get(k).filter(|v| truthy(v)).cloned().unwrap_or(json!(0)),
        );
    }
    o.insert("last_used_at".into(), last_used);
    o.insert("unified".into(), Value::Object(official));
    put_some(&mut o, "last_blocked", a.get("last_blocked"));
    o.insert(
        "window_history".into(),
        a.get("window_history")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert("recent_allocations".into(), json!([]));
    Value::Object(o)
}

impl ProcessAccountQuota {
    async fn rows(&self) -> Vec<Map<String, Value>> {
        let rows = match self.rt.store.accounts().list().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "[panel] accounts read failed");
                Vec::new()
            }
        };
        rows.iter()
            .filter_map(|r| {
                self.rt.accounts.quota.account(&r.account_id).or_else(
                    || match serde_json::to_value(r) {
                        Ok(Value::Object(m)) => Some(m),
                        _ => None,
                    },
                )
            })
            .collect()
    }

    fn policy_for(&self, acc: &Value, routing: &Value) -> Value {
        let tier = acc
            .pointer("/unified/account_tier")
            .filter(|v| truthy(v))
            .or_else(|| acc.get("account_tier").filter(|v| truthy(v)))
            .map(to_js_string)
            .unwrap_or_default();
        let base = resolve_tier_policy(routing.get("tiers"), &tier);
        let vm = acc
            .get("vm_id")
            .filter(|v| truthy(v))
            .and_then(|id| slot_record(&self.rt.slots.vm_store, &to_js_string(id)));
        apply_vm_quota_policy(&base, vm_quota_override_of(vm.as_ref()).as_ref())
    }
}

fn util_ratio(v: Option<&Value>) -> f64 {
    let x = v.map_or(f64::NAN, to_number);
    if !x.is_finite() || x < 0.0 {
        return 0.0;
    }
    if x > 1.5 { x / 100.0 } else { x }
}

pub fn is_near_limit(acc: &Value, policy: &Value, now: f64) -> bool {
    let limit5 = to_number(
        nn(policy.get("limit_5h"))
            .or_else(|| nn(policy.get("safety_ratio")))
            .unwrap_or(&json!(0.85)),
    );
    let limit7 = to_number(
        nn(policy.get("limit_7d"))
            .or_else(|| nn(policy.get("weekly_safety_ratio")))
            .unwrap_or(&json!(0.8)),
    );
    let gate = quota_gate_of(Some(policy));
    let quota = quota_from_account(Some(acc), None, now);
    gate_zone(util_ratio(quota.get("utilization_5h")), limit5, gate) != GATE_OPEN
        || gate_zone(util_ratio(quota.get("utilization_7d")), limit7, gate) != GATE_OPEN
}

#[async_trait]
impl vm2_panel::p10::AccountQuota for ProcessAccountQuota {
    async fn snapshot(&self) -> Value {
        let routing = (self.routing)();
        let engine = self.rt.engine.clone();
        let mut rows = self.rows().await;
        let now = now_ms();
        for row in &mut rows {
            let (Some(vm), Some(account)) = (
                row.get("vm_id").and_then(Value::as_str),
                row.get("account_id").and_then(Value::as_str),
            ) else {
                continue;
            };
            let samples = engine.node_quota_samples(&format!("claude_vm:{vm}"), account);
            super::p6r::merge_passive_windows(row, samples, now);
        }
        let quota = self.rt.accounts.quota.clone();
        format_snapshot(
            routing.get("tiers"),
            &rows,
            &|id| quota.last_used_ms(id),
            &|a| {
                a.get("vm_id")
                    .filter(|v| truthy(v))
                    .map(|v| {
                        let id = to_js_string(v);
                        let claude = engine.node_inflight(&format!("claude_vm:{id}"));
                        let codex = engine.node_inflight(&format!("codex_vm:{id}"));
                        f64::from(claude.saturating_add(codex))
                    })
                    .unwrap_or(0.0)
            },
            now,
        )
    }

    fn ensure(&self, entry: &Value) {
        let id = entry
            .get("account_id")
            .map(to_js_string)
            .unwrap_or_default();
        if id.is_empty() {
            return;
        }
        let vm = entry.get("vm_id").filter(|v| truthy(v)).map(to_js_string);
        let email = entry.get("email").filter(|v| truthy(v)).map(to_js_string);
        let row = self
            .rt
            .accounts
            .ensure(&id, vm.as_deref(), email.as_deref());
        if self.rt.accounts.quota.account(&id).is_none() {
            self.rt.accounts.quota.load(row);
        }
    }

    fn quota_view(&self, acc: &Value, with_config: bool) -> Value {
        let routing = (self.routing)();
        let cfg = if with_config {
            routing.get("quota")
        } else {
            None
        };
        quota_from_account(Some(acc), cfg, now_ms())
    }

    fn near_limit(&self, acc: &Value, _snap: &Value) -> bool {
        let routing = (self.routing)();
        is_near_limit(acc, &self.policy_for(acc, &routing), now_ms())
    }
}

// ------------------------------------------------------------------------------ scheduler view

const VIRTUAL_POOL_IDS: [&str; 5] = [
    "__virtual_claude__",
    "__virtual_codex__",
    "__virtual_gemini__",
    "__virtual_api__",
    "__virtual_all__",
];

fn pool_config(routing: &Value) -> (Value, Value, f64) {
    let pool = vm2_core::routing::normalize::normalize_pool_routing(
        vm2_core::routing::vendors::scheduler(routing, "anthropic"),
    );
    let strategy = pool.get("strategy").cloned().unwrap_or(json!("balanced"));
    let fable =
        to_number(nn(routing.pointer("/concurrency/fable_max_per_account")).unwrap_or(&json!(4)));
    let queue_max = pool.get("queue_max").map_or(50.0, to_number);
    (strategy, n(fable), queue_max)
}

pub fn pool_queue_max(routing: &Value) -> f64 {
    pool_config(routing).2
}

struct SeatRank {
    named: bool,
    catch_all: bool,
    disabled_only: bool,
    rank: Option<f64>,
    reason: Value,
    depth: f64,
}

fn replace_rank(cur: Option<&SeatRank>, next: &SeatRank) -> bool {
    let Some(c) = cur else { return true };
    if next.named != c.named {
        return next.named;
    }
    if next.named {
        if next.disabled_only != c.disabled_only {
            return !next.disabled_only;
        }
        if next.depth != c.depth {
            return next.depth > c.depth;
        }
        if next.rank.is_some() != c.rank.is_some() {
            return next.rank.is_some();
        }
        if let (Some(a), Some(b)) = (next.rank, c.rank) {
            if a != b {
                return a < b;
            }
        }
        return false;
    }
    if next.catch_all != c.catch_all {
        return !next.catch_all;
    }
    false
}

fn live_seat_sessions(node: &Value) -> Vec<Value> {
    use vm2_panel::handlers::slots::view::seat_session_label;
    let live_max_subagents = node.get("max_subagents_per_session");
    node
        .get("sessions")
        .and_then(Value::as_array)
        .map(|ss| {
            ss.iter()
                .filter(|s| num0(s.get("recent_until_ms")) == 0.0)
                .enumerate()
                .map(|(i, s)| {
                    let inflight = num0(s.get("inflight"));
                    let held = num0(s.get("held_until_ms"));
                    let held = (held > 0.0).then_some(held);
                    let subagents_running = num0(s.get("subagents_running"));
                    json!({
                        "index": i + 1,
                        "session_id": seat_session_label(s.get("session_id")).unwrap_or_default(),
                        "state": if inflight > 0.0 || subagents_running > 0.0 { "active" } else if held.is_some() { "held" } else { "occupied" },
                        "inflight": n(inflight),
                        "is_primary": s.get("is_primary").is_some_and(truthy),
                        "subagents_running": n(subagents_running),
                        "subagents_queued": n(num0(s.get("subagents_queued"))),
                        "parent_session_id": seat_session_label(s.get("parent_session_id")),
                        "subagents_max": live_max_subagents,
                        "held_until": held.map_or(Value::Null, n),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_seat_entry(node: &Value, rank: Option<&SeatRank>, default_main_pool: &str) -> Value {
    let live_max = [
        num0(node.get("max_primary_sessions")),
        num0(node.get("max_sessions")),
    ]
    .into_iter()
    .filter(|v| *v > 0.0)
    .reduce(f64::min)
    .or_else(|| {
        if default_main_pool == "openai" {
            return None;
        }
        [
            num0(node.get("effective_max_concurrency")),
            num0(node.get("max_concurrency")),
        ]
        .into_iter()
        .find(|v| *v > 0.0)
    })
    .unwrap_or(0.0);
    let sessions = live_seat_sessions(node);
    let in_flight = num0(node.get("in_flight"));
    let used = match nn(node.get("active_sessions")) {
        _ if default_main_pool == "openai" && nn(node.get("online_sessions")).is_some() => {
            num0(node.get("online_sessions"))
        }
        Some(v) => num0(Some(v)),
        None => sessions.len() as f64,
    };
    let fallback = if node.get("permanent_unschedulable").is_some_and(truthy) {
        node.get("permanent_reason")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("permanent_unschedulable"))
    } else if node.get("schedulable") == Some(&Value::Bool(false)) {
        node.get("unschedulable_reason")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("unschedulable"))
    } else if num0(node.get("cooldown_left_ms")) > 0.0 {
        node.get("node_cooldown_reason")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("cooldown"))
    } else {
        Value::Null
    };
    let mut s = Map::new();
    s.insert("seats_used".into(), n(used));
    s.insert("seats_max".into(), n(live_max));
    // The seat stream also backs the VM view when the full live node is absent.
    if let Some(slots) = node.get("kernel_ready_slots") {
        s.insert("kernel_ready_slots".into(), slots.clone());
        s.insert("kernel_busy".into(), node["kernel_busy"].clone());
    }
    // Prefer the node's own session-gate waiter count (scheduler live snapshot); fall
    // back to the pool-level projection for engines that do not export it yet. The
    // projection smears the pool queue onto every member, which read as ten idle nodes
    // all "排队 10" while one sticky node carried the queue.
    let node_queue = nn(node.get("session_queue_depth")).map(|v| num0(Some(v)));
    s.insert(
        "queue_depth".into(),
        n(node_queue.unwrap_or_else(|| rank.map_or(0.0, |r| r.depth))),
    );
    s.insert("inflight".into(), n(in_flight));
    if let Some(wt) = node
        .get("weight_tier")
        .and_then(Value::as_u64)
        .filter(|w| (1..=10).contains(w))
    {
        s.insert("weight_tier".into(), json!(wt));
    }
    if let Some(rpm) = node.get("recent_rpm").and_then(Value::as_u64) {
        s.insert("rpm".into(), json!(rpm));
    }
    for field in [
        "openai_degraded",
        "quota_reset_7d_at_ms",
        "online_sessions",
        "held_sessions",
        "effective_max_concurrency",
        "sticky_overflow",
        "sticky_overflow_usable",
        "sticky_overflow_limit",
    ] {
        if let Some(value) = node.get(field) {
            s.insert(field.into(), value.clone());
        }
    }
    s.insert("sessions".into(), Value::Array(sessions));
    s.insert(
        "schedule_rank".into(),
        rank.and_then(|r| r.rank).map_or(Value::Null, n),
    );
    s.insert(
        "schedule_rank_reason".into(),
        match rank.map(|r| r.reason.clone()).filter(|v| !v.is_null()) {
            Some(r) => r,
            None => fallback,
        },
    );
    s.insert(
        "main_pool".into(),
        node.get("main_pool")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!(default_main_pool)),
    );
    if let Some(v) = node.get("availability_state").filter(|v| truthy(v)) {
        s.insert("availability_state".into(), v.clone());
    }
    if let Some(v) = node.get("restricted").filter(|v| v.is_boolean()) {
        s.insert("restricted".into(), v.clone());
    }
    for k in ["restrict_reasons", "unavailable_reasons"] {
        if let Some(v) = node.get(k).filter(|v| v.is_array()) {
            s.insert(k.into(), v.clone());
        }
    }
    for k in ["restriction_until_ms", "effective_sub_weight"] {
        let x = num0(node.get(k));
        if x > 0.0 {
            s.insert(k.into(), n(x));
        }
    }
    Value::Object(s)
}

fn build_gemini_seat_entry(node: &Value, rank: Option<&SeatRank>) -> Value {
    let in_flight = num0(node.get("in_flight"));
    let live_max = [
        num0(node.get("effective_max_concurrency")),
        num0(node.get("max_concurrency")),
    ]
    .into_iter()
    .find(|v| *v != 0.0)
    .unwrap_or(0.0);
    let mut s = Map::new();
    s.insert("seats_used".into(), n(in_flight));
    s.insert("seats_max".into(), n(live_max));
    let node_queue = nn(node.get("session_queue_depth")).map(|v| num0(Some(v)));
    s.insert(
        "queue_depth".into(),
        n(node_queue.unwrap_or_else(|| rank.map_or(0.0, |r| r.depth))),
    );
    let sessions = live_seat_sessions(node);
    let active_sessions = match nn(node.get("active_sessions")) {
        Some(v) => num0(Some(v)),
        None => sessions.len() as f64,
    };
    s.insert("inflight".into(), n(in_flight));
    s.insert("active_sessions".into(), n(active_sessions));
    if let Some(wt) = node
        .get("weight_tier")
        .and_then(Value::as_u64)
        .filter(|w| (1..=10).contains(w))
    {
        s.insert("weight_tier".into(), json!(wt));
    }
    if let Some(rpm) = node.get("recent_rpm").and_then(Value::as_u64) {
        s.insert("rpm".into(), json!(rpm));
    }
    for field in [
        "online_sessions",
        "held_sessions",
        "sticky_overflow",
        "sticky_overflow_usable",
        "sticky_overflow_limit",
    ] {
        if let Some(value) = node.get(field) {
            s.insert(field.into(), value.clone());
        }
    }
    s.insert("sessions".into(), Value::Array(sessions));
    s.insert(
        "schedule_rank".into(),
        rank.and_then(|r| r.rank).map_or(Value::Null, n),
    );
    s.insert(
        "schedule_rank_reason".into(),
        rank.map(|r| r.reason.clone()).unwrap_or(Value::Null),
    );
    s.insert(
        "main_pool".into(),
        node.get("main_pool")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("google")),
    );
    if let Some(v) = node.get("availability_state").filter(|v| truthy(v)) {
        s.insert("availability_state".into(), v.clone());
    }
    if let Some(v) = node.get("restricted").filter(|v| v.is_boolean()) {
        s.insert("restricted".into(), v.clone());
    }
    let inf_i = (in_flight.is_finite() && in_flight >= 0.0).then_some(in_flight as i64);
    let max_i = (live_max.is_finite() && live_max > 0.0).then_some(live_max as i64);
    let reasons = vm2_gemini_admin::envview::attribute_gemini_saturation(
        node.get("restrict_reasons"),
        inf_i,
        max_i,
    );
    s.insert(
        "restrict_reasons".into(),
        Value::Array(reasons.into_iter().map(Value::from).collect()),
    );
    if let Some(v) = node.get("unavailable_reasons").filter(|v| v.is_array()) {
        s.insert("unavailable_reasons".into(), v.clone());
    }
    for k in ["restriction_until_ms", "effective_sub_weight"] {
        let x = num0(node.get(k));
        if x > 0.0 {
            s.insert(k.into(), n(x));
        }
    }
    Value::Object(s)
}

/// `poolScheduler.seatSnapshot(liveSnap)` for Claude (`claude_vm`), Codex (`codex_vm`), and
/// Gemini (`gemini_env`) nodes from the live scheduler engine snapshot.
pub fn seat_snapshot(snap: Option<&Value>, queue_max_cfg: f64) -> Map<String, Value> {
    let mut seats = Map::new();
    let mut codex_seats = Map::new();
    let mut gemini_seats = Map::new();
    let mut out = Map::new();
    let Some(snap) = snap.filter(|s| s.get("nodes").is_some_and(Value::is_array)) else {
        out.insert("seats".into(), Value::Object(seats));
        out.insert("codex_seats".into(), Value::Object(codex_seats));
        out.insert("gemini_seats".into(), Value::Object(gemini_seats));
        out.insert("global_queue_depth".into(), json!(0));
        out.insert("queue_max".into(), n(queue_max_cfg));
        out.insert("pools".into(), json!([]));
        return out;
    };
    let nodes = snap["nodes"].as_array().cloned().unwrap_or_default();
    let pools = snap
        .get("pools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let enabled: HashSet<String> = nodes
        .iter()
        .filter(|n| {
            n.get("schedulable") != Some(&Value::Bool(false))
                && !n.get("permanent_unschedulable").is_some_and(truthy)
        })
        .map(|n| n.get("node_key").map(to_js_string).unwrap_or_default())
        .collect();
    let mut ranks: HashMap<String, SeatRank> = HashMap::new();
    for pool in &pools {
        let pid = pool.get("pool_id").map(to_js_string).unwrap_or_default();
        if pid.is_empty() {
            continue;
        }
        let named = !VIRTUAL_POOL_IDS.contains(&pid.as_str());
        if named && pool.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        let depth = num0(pool.get("queue_depth"));
        for e in pool
            .get("ranked_nodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let key = e.get("node_key").map(to_js_string).unwrap_or_default();
            if key.is_empty() {
                continue;
            }
            let rank = e
                .get("rank")
                .and_then(Value::as_f64)
                .filter(|r| r.is_finite());
            let disabled_only = named
                && e.get("exclude_reason").and_then(Value::as_str) == Some("disabled")
                && enabled.contains(&key);
            let reason = match e.get("exclude_reason").filter(|v| truthy(v)) {
                Some(r) => r.clone(),
                None if rank.is_some() => json!("eligible"),
                None => Value::Null,
            };
            let cand = SeatRank {
                named,
                catch_all: pid == "__virtual_all__",
                disabled_only,
                rank,
                reason,
                depth: if disabled_only { 0.0 } else { depth },
            };
            if replace_rank(ranks.get(&key), &cand) {
                ranks.insert(key, cand);
            }
        }
    }
    for node in &nodes {
        let node_type = node.get("node_type").and_then(Value::as_str).unwrap_or("");
        if node_type == "gemini_env" {
            let env_id = node
                .get("node_id")
                .map(to_js_string)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if env_id.is_empty() {
                continue;
            }
            let key = node
                .get("node_key")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_else(|| format!("gemini_env:{env_id}"));
            let rank = ranks.get(&key);
            gemini_seats.insert(env_id, build_gemini_seat_entry(node, rank));
            continue;
        }
        if node_type != "claude_vm" && node_type != "codex_vm" {
            continue;
        }
        let vm_id = node
            .get("node_id")
            .map(to_js_string)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if vm_id.is_empty() {
            continue;
        }
        let key = node
            .get("node_key")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_else(|| format!("{node_type}:{vm_id}"));
        let rank = ranks.get(&key);
        if node_type == "codex_vm" {
            codex_seats.insert(vm_id, build_seat_entry(node, rank, "openai"));
        } else {
            seats.insert(vm_id, build_seat_entry(node, rank, "anthropic"));
        }
    }
    let claude_depth: f64 = pools
        .iter()
        .filter(|p| p.get("main_pool").map(to_js_string).as_deref() == Some("anthropic"))
        .map(|p| num0(p.get("queue_depth")))
        .sum();
    let codex_depth: f64 = pools
        .iter()
        .filter(|p| p.get("main_pool").map(to_js_string).as_deref() == Some("openai"))
        .map(|p| num0(p.get("queue_depth")))
        .sum();
    out.insert("seats".into(), Value::Object(seats));
    out.insert("codex_seats".into(), Value::Object(codex_seats));
    out.insert("gemini_seats".into(), Value::Object(gemini_seats));
    out.insert(
        "global_queue_depth".into(),
        n(num0(snap.get("global_queue_depth"))),
    );
    out.insert("claude_queue_depth".into(), n(claude_depth));
    out.insert("codex_queue_depth".into(), n(codex_depth));
    let qm = num0(snap.get("queue_max"));
    out.insert(
        "queue_max".into(),
        n(if qm != 0.0 { qm } else { queue_max_cfg }),
    );
    out.insert("pools".into(), Value::Array(pools));
    out.insert(
        "main_pools".into(),
        snap.get("main_pools")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out
}

/// `poolScheduler.snapshot(liveSnap)` including live `codex_seats`.
pub fn pool_scheduler_snapshot(live: Option<&Value>, routing: &Value) -> Value {
    let (strategy, fable, queue_max) = pool_config(routing);
    let seat = seat_snapshot(live, queue_max);
    let mut q = Map::new();
    q.insert(
        "global_queue_depth".into(),
        seat.get("global_queue_depth").cloned().unwrap_or(json!(0)),
    );
    q.insert(
        "queue_max".into(),
        seat.get("queue_max").cloned().unwrap_or(n(queue_max)),
    );
    if let Some(c) = nn(seat.get("claude_queue_depth")) {
        q.insert("claude_queue_depth".into(), c.clone());
    }
    if let Some(c) = nn(seat.get("codex_queue_depth")) {
        q.insert("codex_queue_depth".into(), c.clone());
    }
    json!({
        "engine": "rust",
        "strategy": strategy,
        "fable_max_per_account": fable,
        "inflight": {},
        "inflight_family": {},
        "waiters": {},
        "health_cache": {},
        "seats": seat.get("seats").cloned().unwrap_or(json!({})),
        "codex_seats": seat.get("codex_seats").cloned().unwrap_or(json!({})),
        "gemini_seats": seat.get("gemini_seats").cloned().unwrap_or(json!({})),
        "main_pools": seat.get("main_pools").cloned().unwrap_or(Value::Null),
        "pool_queue": Value::Object(q),
    })
}

/// The engine's live snapshot as the panel client reads it.
pub fn live_snapshot(engine: &Arc<SchedulerEngine>) -> Option<Value> {
    serde_json::to_value(engine.live_snapshot())
        .ok()
        .filter(|v| {
            v.get("ok") != Some(&Value::Bool(false)) && v.get("nodes").is_some_and(Value::is_array)
        })
}

/// `stickyStats({ includeSessions: true, routingConfig })` over the shared `SchedulerEngine`.
pub fn sticky_stats(engine: &Arc<SchedulerEngine>, routing: &Value) -> Value {
    let q = scheduler_proto::ipc::StickyQuery {
        limit: Some(1000),
        ..Default::default()
    };
    let res = serde_json::to_value(engine.query_sticky(&q)).unwrap_or(Value::Null);
    let now = now_ms();
    let mut sessions = Map::new();
    let (mut active_sessions, mut active_machines, mut hits) = (0u64, 0u64, 0.0f64);
    for b in res
        .get("bindings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if num0(b.get("expires_at_ms")) <= now {
            continue;
        }
        hits += num0(b.get("hits"));
        match b.get("scope_kind").and_then(Value::as_str) {
            Some("machine") => active_machines += 1,
            Some("session") => {
                active_sessions += 1;
                let fam = b
                    .get("model_family")
                    .filter(|v| truthy(v))
                    .map(to_js_string)
                    .unwrap_or_else(|| "default".into());
                let ident = b
                    .get("identity_id")
                    .map(to_js_string)
                    .unwrap_or_else(|| "undefined".into());
                let node_key = b
                    .get("node_key")
                    .filter(|v| truthy(v))
                    .cloned()
                    .unwrap_or_else(|| {
                        json!(format!(
                            "{}:{}",
                            b.get("node_type").map(to_js_string).unwrap_or_default(),
                            b.get("node_id").map(to_js_string).unwrap_or_default()
                        ))
                    });
                let mut s = Map::new();
                put_some(&mut s, "vm_id", b.get("node_id"));
                s.insert("node_key".into(), node_key);
                put_some(&mut s, "pool_id", b.get("pool_id"));
                put_some(&mut s, "model_family", b.get("model_family"));
                put_some(&mut s, "bound_at", b.get("bound_at_ms"));
                put_some(&mut s, "last_seen", b.get("last_seen_ms"));
                put_some(&mut s, "expires_at", b.get("expires_at_ms"));
                put_some(&mut s, "hits", b.get("hits"));
                put_some(&mut s, "generation", b.get("generation"));
                s.insert(
                    "stood_in".into(),
                    json!(b.get("stood_in").is_some_and(truthy)),
                );
                sessions.insert(format!("{fam}:{ident}"), Value::Object(s));
            }
            _ => {}
        }
    }
    let st = routing.get("sticky");
    json!({
        "enabled": st.and_then(|s| s.get("enabled")) != Some(&Value::Bool(false)),
        "mode": st.and_then(|s| s.get("mode")).filter(|v| truthy(v)).cloned().unwrap_or(json!("conversation")),
        "source": "rust_scheduler",
        "active_sessions": active_sessions,
        "active_machines": active_machines,
        "total_hits": n(hits),
        "sessions": Value::Object(sessions),
    })
}

/// `ctx.poolScheduler` / `ctx.runtimeRepo` for `/admin/routing` and the dashboard.
pub struct ProcessSchedulerView {
    pub engine: Arc<SchedulerEngine>,
    pub store: vm2_store::Store,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
}

#[async_trait]
impl vm2_panel::p10::SchedulerView for ProcessSchedulerView {
    async fn pool_snapshot(&self) -> Value {
        pool_scheduler_snapshot(live_snapshot(&self.engine).as_ref(), &(self.routing)())
    }
    async fn account_runtime(&self) -> Vec<Value> {
        match self.store.account_runtime().list().await {
            Ok(rows) => rows
                .iter()
                .filter_map(|r| serde_json::to_value(r).ok())
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "[panel] account_runtime read failed");
                Vec::new()
            }
        }
    }
}

// ------------------------------------------------------------------------------ pool live

/// How long the pools build waits for the Gemini host's environment list.
const GEMINI_LIST_WAIT: std::time::Duration = std::time::Duration::from_millis(1_500);

/// The pool views' live context (`assembleLiveContext`).
pub struct ProcessPoolLive {
    pub engine: Arc<SchedulerEngine>,
    pub store: vm2_store::Store,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub gemini_host: Arc<dyn vm2_gemini_admin::host_api::HostApi>,
    pub gemini_prefs: Option<Arc<vm2_gemini_admin::prefs::SlotPrefs>>,
    pub on_resync: ResyncCallback,
    gemini_cache: parking_lot::Mutex<(Option<std::time::Instant>, Vec<Value>)>,
}

impl ProcessPoolLive {
    pub fn new(
        engine: Arc<SchedulerEngine>,
        store: vm2_store::Store,
        routing: Arc<dyn Fn() -> Value + Send + Sync>,
        gemini_host: Arc<dyn vm2_gemini_admin::host_api::HostApi>,
        gemini_prefs: Option<Arc<vm2_gemini_admin::prefs::SlotPrefs>>,
        on_resync: ResyncCallback,
    ) -> Self {
        Self {
            engine,
            store,
            routing,
            gemini_host,
            gemini_prefs,
            on_resync,
            gemini_cache: parking_lot::Mutex::new((None, Vec::new())),
        }
    }
}

#[async_trait]
impl vm2_panel::p10::PoolLive for ProcessPoolLive {
    fn live_snapshot(&self) -> Option<Value> {
        live_snapshot(&self.engine)
    }

    fn pool_snapshot(&self, live: Option<&Value>) -> Option<Value> {
        Some(pool_scheduler_snapshot(live, &(self.routing)()))
    }

    fn gemini_envs(&self) -> Vec<Value> {
        {
            let g = self.gemini_cache.lock();
            if g.0
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(10))
            {
                return g.1.clone();
            }
        }
        let host = self.gemini_host.clone();
        // Node reads the in-memory scheduler list here; the host round-trip is bounded so a busy
        // Gemini host cannot hold the pools build (and its blocking thread) past the wait. On a
        // timeout the previous list is kept, however old.
        let fetched = match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    h.block_on(async move {
                        tokio::time::timeout(GEMINI_LIST_WAIT, host.call("list", json!({})))
                            .await
                            .ok()?
                            .ok()
                            .and_then(|v| v.get("environments").and_then(Value::as_array).cloned())
                    })
                })
            }
            _ => None,
        };
        let mut g = self.gemini_cache.lock();
        if let Some(list) = fetched {
            g.0 = Some(std::time::Instant::now());
            g.1 = list;
        }
        g.1.clone()
    }

    async fn gemini_prefs(&self) -> Value {
        match &self.gemini_prefs {
            Some(p) => Value::Object(p.all()),
            None => Value::Object(Map::new()),
        }
    }

    async fn slot_identities(&self, ids: &[String]) -> Option<HashMap<String, Value>> {
        let map = self.store.slot_identities().list_by_ids(ids).await.ok()?;
        Some(
            map.into_iter()
                .filter_map(|(k, v)| serde_json::to_value(v).ok().map(|v| (k, v)))
                .collect(),
        )
    }

    async fn sync_config(&self, reason: &str) {
        (self.on_resync)(reason);
    }
}

// ------------------------------------------------------------------------------ dashboard facts

/// Host / proxy facts of `/api/panel/dashboard`, and its per-slot view.
pub struct ProcessDashboardFacts {
    pub proxies: Arc<vm2_panel::handlers::proxies::ProxyService>,
    pub slots: Arc<dyn vm2_panel::services::SlotDirectory>,
    pub cluster_nodes: Arc<dyn vm2_panel::handlers::proxies::NodeList>,
    pub started: std::time::Instant,
    pub slot_data: Arc<dyn vm2_panel::handlers::slots::SlotDataSource>,
    pub host_memory: Option<Arc<HostMemoryPressure>>,
}

/// Live inputs prefetched for `/api/panel/vms`, `/api/panel/vms/:id`, and `/api/panel/dashboard`.
pub struct LiveListInputs {
    pub accounts: Arc<dyn vm2_panel::p10::AccountQuota>,
    pub engine: Arc<SchedulerEngine>,
    pub store: vm2_store::Store,
    pub facts: std::sync::OnceLock<std::sync::Weak<ProcessDashboardFacts>>,
    pub host: Option<Arc<HostPlane>>,
    pub project_root: std::path::PathBuf,
    pub slots: Option<Arc<SlotPlane>>,
}

pub async fn live_credentials(
    host: &Arc<HostPlane>,
    project_root: &std::path::Path,
    records: &[Value],
    cache_ms: f64,
) -> Vec<(String, Value, Option<Value>)> {
    let root = project_root.to_path_buf();
    let host = host.clone();
    let probe: crate::cp_wire::live_cred_cache::ProbeFn = Arc::new(move |vm: Value| {
        let (host, root) = (host.clone(), root.clone());
        Box::pin(async move {
            let id = vm.get("id").map(to_js_string).unwrap_or_default();
            let home = root.join("vms").join(&id).join("cli-home");
            let file = vm2_panel::swr::spawn_blocking_load(move || {
                vm2_oauth::credfile::read_slot_credential_identity(&home)
            })
            .await
            .ok()
            .flatten();
            // A stopped slot has no kernel UDS to probe, but still keeps the local credential
            // file fallback so the panel shows its latest expiry.
            let stopped = vm
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("stopped"));
            let health = if stopped {
                json!({ "ok": false, "code": "worker_unavailable", "error": "slot stopped" })
            } else {
                host.supervisor.health(&vm, 1200).await
            };
            (health, file)
        })
    });
    crate::cp_wire::live_cred_cache::global()
        .collect(
            &project_root.to_string_lossy(),
            records,
            cache_ms,
            crate::cp_wire::live_cred_cache::DEFAULT_CONCURRENCY,
            probe,
        )
        .await
        .into_iter()
        .map(|(id, (health, file))| (id, health, file))
        .collect()
}

pub fn build_daily_sessions_map(
    engine: &SchedulerEngine,
    records: &[Value],
    account_snapshot: Option<&Value>,
    routing: &Value,
    now_f: f64,
) -> HashMap<String, Value> {
    let gate_cfg = vm2_core::routing::normalize::normalize_daily_session_gate(
        routing.pointer("/quota/daily_session_gate"),
    );
    let reset_tz = gate_cfg
        .get("reset_timezone")
        .and_then(Value::as_str)
        .unwrap_or("UTC");
    let now_u64 = now_f.max(0.0) as u64;
    let snap_accounts = account_snapshot
        .and_then(|s| s.get("accounts"))
        .and_then(Value::as_array);
    let mut out = HashMap::new();
    for vm in records {
        let Some(id) = vm
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let is_codex = vm2_schedcfg::codex::is_codex_vm(vm);
        let node_key = if is_codex {
            format!("codex_vm:{id}")
        } else {
            format!("claude_vm:{id}")
        };
        let mut acc_key = if is_codex {
            vm2_schedcfg::codex::resolve_codex_account_session_key(vm)
        } else {
            vm2_schedcfg::claude::resolve_account_session_key(vm)
        };
        if !is_codex && (acc_key.is_empty() || acc_key == id || acc_key == node_key) {
            if let Some(accs) = snap_accounts {
                if let Some(found) = accs.iter().find(|a| {
                    a.get("vm_id").and_then(Value::as_str) == Some(id)
                        || a.get("account_id").and_then(Value::as_str) == Some(id)
                }) {
                    if let Some(aid) = found
                        .get("account_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        acc_key = aid.to_owned();
                    }
                }
            }
        }
        let lookup_key = if acc_key.is_empty() {
            node_key.as_str()
        } else {
            acc_key.as_str()
        };
        let (used, pending) = engine.daily_session_counts(lookup_key, &node_key, reset_tz, now_u64);
        if let Some(mut view) = vm2_panel::handlers::slots::view::build_daily_session_view(
            vm, routing, used, pending, now_f,
        ) {
            let (h_used, h_release) = engine.hourly_session_counts(lookup_key, now_u64);
            vm2_panel::handlers::slots::view::attach_hourly_session_view(
                &mut view, vm, routing, h_used, h_release,
            );
            out.insert(id.to_owned(), view);
        }
    }
    out
}

impl LiveListInputs {
    pub async fn fill_with(
        &self,
        records: &[Value],
        i: &mut vm2_panel::handlers::slots::ListInputs,
        live_cache_ms: f64,
    ) {
        let routing = i.routing.clone();
        // Every read below is independent of the others: run them at once instead of one after
        // another (the list used to pay the sum of seven round trips on every miss).
        let timed = |t: std::time::Instant| t.elapsed().as_millis() as u64;
        let accounts = async {
            let t = std::time::Instant::now();
            if i.account_snapshot.is_some() {
                return (None, timed(t));
            }
            let mut snap = self.accounts.snapshot().await;
            // The first inference may precede the asynchronous account insert.
            if let Some(rows) = snap["accounts"].as_array_mut() {
                let known: HashSet<String> = rows
                    .iter()
                    .filter_map(|a| a["account_id"].as_str().map(str::to_owned))
                    .collect();
                let now = now_ms();
                for vm in records {
                    let Some(id) = vm["id"].as_str() else {
                        continue;
                    };
                    let account = vm2_schedcfg::claude::resolve_account_session_key(vm);
                    if known.contains(&account) || vm2_schedcfg::codex::is_codex_vm(vm) {
                        continue;
                    }
                    let node = format!("claude_vm:{id}");
                    let samples = self.engine.node_quota_samples(&node, &account);
                    if samples.iter().all(Option::is_none) {
                        continue;
                    }
                    let mut row = Map::new();
                    row.insert("account_id".into(), json!(account));
                    row.insert("vm_id".into(), json!(id));
                    super::p6r::merge_passive_windows(&mut row, samples, now);
                    if row.contains_key("unified") {
                        rows.push(format_account(
                            &row,
                            None,
                            f64::from(self.engine.node_inflight(&node)),
                            now,
                        ));
                    }
                }
            }
            (Some(snap), timed(t))
        };
        let want_runtime = i.runtime_by_id.is_none();
        let runtime = async {
            let t = std::time::Instant::now();
            if !want_runtime {
                return (None, timed(t));
            }
            let m = match self.store.account_runtime().list().await {
                Ok(rows) => rows
                    .into_iter()
                    .map(|row| {
                        let id = row.account_id.clone()?;
                        Some((id, serde_json::to_value(row).ok()?))
                    })
                    .collect::<Option<HashMap<_, _>>>(),
                Err(_) => {
                    tracing::warn!("[panel] account_runtime list failed, snapshot is incomplete");
                    None
                }
            };
            (m, timed(t))
        };
        let want_identities = i.slot_identities.is_none();
        let identities = async {
            if !want_identities {
                return None;
            }
            let ids: Vec<String> = records
                .iter()
                .filter_map(|r| r.get("id").map(to_js_string))
                .collect();
            self.store
                .slot_identities()
                .list_by_ids(&ids)
                .await
                .ok()
                .map(|map| {
                    map.into_iter()
                        .filter_map(|(k, v)| serde_json::to_value(v).ok().map(|v| (k, v)))
                        .collect()
                })
        };
        let want_pool = i.proxy_pool.is_none();
        let pool = async {
            let t = std::time::Instant::now();
            let p = match self.facts.get().and_then(std::sync::Weak::upgrade) {
                Some(f) if want_pool => f.pool_snapshot_async().await,
                _ => None,
            };
            (p, timed(t))
        };
        let want_creds = i.live_health.is_empty() && i.credential_files.is_empty();
        let creds = async {
            let t = std::time::Instant::now();
            let rows = match &self.host {
                Some(host) if want_creds => {
                    live_credentials(host, &self.project_root, records, live_cache_ms).await
                }
                _ => Vec::new(),
            };
            (rows, timed(t))
        };
        let want_penalties = i.node_penalties.is_empty();
        let penalties = async {
            let t = std::time::Instant::now();
            let m = if want_penalties {
                Some(
                    crate::cp_wire::panel_facts::node_penalty_map(
                        &self.store,
                        &self.engine,
                        now_ms(),
                    )
                    .await,
                )
            } else {
                None
            };
            (m, timed(t))
        };
        let t_sched = std::time::Instant::now();
        let live = live_snapshot(&self.engine);
        let sched_ms = timed(t_sched);
        let (
            (snap, accounts_ms),
            (runtime, runtime_ms),
            identities,
            (pool, pool_ms),
            (creds, creds_ms),
            (penalties, penalties_ms),
        ) = tokio::join!(accounts, runtime, identities, pool, creds, penalties);

        if let Some(snap) = snap {
            if i.tiers.is_none() {
                i.tiers = snap.get("tiers").cloned();
            }
            i.account_snapshot = Some(snap);
        }
        i.phase_ms.push(("accounts", accounts_ms));
        if i.quota_config.is_null() {
            i.quota_config = routing.get("quota").cloned().unwrap_or_else(|| json!({}));
        }
        if i.concurrency.is_none() {
            i.concurrency = routing.get("concurrency").cloned();
        }
        if i.pool.is_null() || i.pool.as_object().is_some_and(|o| o.is_empty()) {
            i.pool = pool_scheduler_snapshot(live.as_ref(), &routing);
        }
        if let Some(l) = live.as_ref().filter(|_| i.live_nodes.is_empty()) {
            for node in l
                .get("nodes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(k) = node.get("node_key").filter(|k| truthy(k)) {
                    i.live_nodes.insert(to_js_string(k), node.clone());
                }
            }
            if i.live_main_pools.is_none() {
                i.live_main_pools = l.get("main_pools").filter(|v| truthy(v)).cloned();
            }
        }
        if i.daily_sessions.is_none() {
            i.daily_sessions = Some(build_daily_sessions_map(
                &self.engine,
                records,
                i.account_snapshot.as_ref(),
                &routing,
                now_ms(),
            ));
        }
        i.phase_ms.push(("sched", sched_ms));
        if want_runtime {
            i.runtime_unavailable = runtime.is_none();
            i.runtime_by_id = runtime;
        }
        i.phase_ms.push(("runtime", runtime_ms));
        if identities.is_some() {
            i.slot_identities = identities;
        }
        if pool.is_some() {
            i.proxy_pool = pool;
        }
        i.phase_ms.push(("pool", pool_ms));
        for (id, health, file) in creds {
            if let Some(f) = file {
                i.credential_files.insert(id.clone(), f);
            }
            i.live_health.insert(id, health);
        }
        i.phase_ms.push(("live_creds", creds_ms));
        if let Some(p) = penalties {
            i.node_penalties = p;
        }
        if i.kernel_faults.is_empty() {
            if let Some(w) = self.slots.as_ref().and_then(|s| s.kernel_watch.get()) {
                i.kernel_faults = crate::cp_wire::panel_facts::kernel_fault_map(&w.faults, records);
            }
        }
        i.phase_ms.push(("penalties", penalties_ms));
    }
}

impl ProcessDashboardFacts {
    /// The pool rows + config for the views: one bounded read of `ProxyService.ctl` (the prober
    /// and exit writes hold it across their PostgreSQL save), the previous copy when it stays busy.
    /// The 1000+ public views are built from the copy off the lock, on a blocking thread: building
    /// them under the lock made every `/vms` build, probe and Gemini inventory queue behind each
    /// other (`pool=` 1.1-17.8 s in the 2.0.233 cutover).
    async fn pool_rows(&self) -> Arc<vm2_panel::handlers::proxies::PoolRowsCopy> {
        self.proxies
            .pool_copy(vm2_panel::handlers::proxies::POOL_READ_WAIT)
            .await
    }

    pub(crate) async fn pool_snapshot_async(&self) -> Option<Value> {
        let (vms, pool) = tokio::join!(self.slots.list_views(), self.pool_rows());
        let nodes = self.cluster_nodes.nodes();
        vm2_panel::swr::spawn_blocking_load(move || {
            let anthropic =
                |_p: &vm2_slot::jscompat_local::json::JsObject| -> Option<Value> { None };
            let input = vm2_panel::handlers::proxy_view::SnapshotInput {
                rows: &pool.rows,
                config: &pool.config,
                facts: vm2_panel::handlers::proxy_view::SlotFacts {
                    vms: &vms,
                    nodes: &nodes,
                },
                probing: false,
                anthropic: &anthropic,
            };
            Value::Object(vm2_panel::handlers::proxy_view::pool_snapshot(&input))
        })
        .await
        .ok()
    }

    async fn proxy_snapshot_async(&self) -> Option<Value> {
        let (vms, pool) = tokio::join!(self.slots.list_views(), self.pool_rows());
        let nodes = self.cluster_nodes.nodes();
        vm2_panel::swr::spawn_blocking_load(move || {
            let anthropic =
                |_p: &vm2_slot::jscompat_local::json::JsObject| -> Option<Value> { None };
            let input = vm2_panel::handlers::proxy_view::SnapshotInput {
                rows: &pool.rows,
                config: &pool.config,
                facts: vm2_panel::handlers::proxy_view::SlotFacts {
                    vms: &vms,
                    nodes: &nodes,
                },
                probing: false,
                anthropic: &anthropic,
            };
            Value::Object(vm2_panel::handlers::proxy_view::panel_snapshot(
                &input, "admin", None,
            ))
        })
        .await
        .ok()
    }
}

fn read_proc(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn meminfo() -> Option<(f64, f64)> {
    let t = read_proc("/proc/meminfo")?;
    let field = |k: &str| -> Option<f64> {
        t.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<f64>().ok())
            .map(|kb| kb * 1024.0)
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

fn loadavg() -> [f64; 3] {
    let t = read_proc("/proc/loadavg").unwrap_or_default();
    let mut it = t
        .split_whitespace()
        .map(|v| v.parse::<f64>().unwrap_or(0.0));
    [
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
    ]
}

fn rss_bytes() -> f64 {
    read_proc("/proc/self/statm")
        .and_then(|t| {
            t.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<f64>().ok())
        })
        .map_or(0.0, |pages| pages * 4096.0)
}

fn host_uptime() -> f64 {
    read_proc("/proc/uptime")
        .and_then(|t| {
            t.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

fn round1(x: f64) -> f64 {
    vm2_store::jscompat_local::math_round(x * 10.0) / 10.0
}

pub(super) fn host_cpu_stats(load1: f64) -> (f64, f64) {
    // /proc/loadavg covers the host, while available_parallelism respects the gateway's CPU quota.
    #[cfg(unix)]
    // SAFETY: sysconf takes a valid selector and no pointers.
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    #[cfg(not(unix))]
    let online = -1;
    cpu_stats_for_load(load1, online, || {
        std::thread::available_parallelism().map_or(1, usize::from)
    })
}

fn cpu_stats_for_load(
    load1: f64,
    online: libc::c_long,
    fallback: impl FnOnce() -> usize,
) -> (f64, f64) {
    let cpus = if online > 0 {
        online as f64
    } else {
        fallback() as f64
    };
    let cpu_pct = round1((load1 / cpus * 100.0).clamp(0.0, 100.0));
    (cpus, cpu_pct)
}

/// Local host figures from `/proc`. `cpu_pct` is the 1-minute load per CPU, not a measured CPU
/// share; `memory_pressure` is null until this machine was sampled.
pub fn host_stats(started: std::time::Instant, host_memory: Option<&HostMemoryPressure>) -> Value {
    let [l1, l5, l15] = loadavg();
    let (cpus, cpu_pct) = host_cpu_stats(l1);
    let (total, avail) = meminfo().unwrap_or((0.0, 0.0));
    let used = (total - avail).max(0.0);
    let pct = if total > 0.0 {
        round1(used / total * 100.0)
    } else {
        0.0
    };
    let rss = rss_bytes();
    let memory_pressure = crate::cp_wire::slots::host_memory_pressure_of(
        host_memory,
        vm2_slotjobs::host_memory::LOCAL,
    );
    json!({
        "cpu_count": n(cpus),
        "load1": n(l1),
        "load5": n(l5),
        "load15": n(l15),
        "cpu_pct": n(cpu_pct),
        "mem_total": n(total),
        "mem_free": n(avail),
        "mem_used": n(used),
        "mem_pct": n(pct),
        "rss": n(rss),
        "uptime": n(host_uptime()),
        "proc_uptime": n(started.elapsed().as_secs_f64()),
        "memory_pressure": memory_pressure,
    })
}

fn block_on<T: Send>(f: impl std::future::Future<Output = T> + Send) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        _ => None,
    }
}

#[async_trait]
impl vm2_panel::p10::dashboard::DashboardFacts for ProcessDashboardFacts {
    async fn vm_views(
        &self,
        listed: Vec<Value>,
        _active: Option<&str>,
        bypass: bool,
    ) -> Vec<Value> {
        self.vm_snapshot(listed, _active, bypass).await.0
    }

    async fn vm_snapshot(
        &self,
        listed: Vec<Value>,
        _active: Option<&str>,
        bypass: bool,
    ) -> (Vec<Value>, bool) {
        let (records, complete) = self.slot_data.records_snapshot().await;
        let inputs = self.slot_data.inputs(&records, bypass).await;
        let now = now_ms();
        let by_id: HashMap<String, &Value> = records
            .iter()
            .filter_map(|r| r.get("id").map(|id| (to_js_string(id), r)))
            .collect();
        let complete = complete
            && !inputs.runtime_unavailable
            && by_id.len() == listed.len()
            && listed
                .iter()
                .all(|s| s["id"].as_str().is_some_and(|id| by_id.contains_key(id)));
        let views = listed
            .into_iter()
            .map(|s| {
                let id = s.get("id").map(to_js_string).unwrap_or_default();
                let summary = match by_id.get(&id) {
                    Some(raw) => vm2_panel::handlers::slots::summary::summarize_vm_with_routing(
                        raw,
                        now,
                        Some(&inputs.routing),
                    ),
                    None => s,
                };
                vm2_panel::handlers::slots::view::enrich_vm(&summary, &inputs, "admin", now)
            })
            .collect();
        (views, complete)
    }

    fn host_stats(&self) -> Value {
        host_stats(self.started, self.host_memory.as_deref())
    }

    fn proxy_snapshot(&self) -> Option<Value> {
        block_on(self.proxy_snapshot_async()).flatten()
    }
}

// ------------------------------------------------------------------------------ probe / oauth

/// `panel.buildProbeOne({ id, hop, force })` through OAUTH2's usage plane.
pub struct ProcessUsageProbe {
    pub rt: Arc<P6Runtime>,
}

#[async_trait]
impl vm2_panel::p10::UsageProbe for ProcessUsageProbe {
    async fn probe_one(
        &self,
        id: &str,
        hop: bool,
        force: bool,
    ) -> Result<Value, vm2_panel::p10::ProbeFailure> {
        let Some(u) = self.rt.usage.get().cloned() else {
            return Err(vm2_panel::p10::ProbeFailure {
                status: 503,
                body: json!({ "ok": false, "error": { "code": "usage_probe_unwired", "message": "usage plane not attached" } }),
            });
        };
        let r = u.probe_one(id, hop, force).await;
        match r.get("status").and_then(Value::as_u64) {
            Some(st) if r.get("body").is_some() => Err(vm2_panel::p10::ProbeFailure {
                status: st as u16,
                body: r["body"].clone(),
            }),
            _ => Ok(r
                .get("data")
                .filter(|_| r.get("ok").is_some())
                .cloned()
                .unwrap_or(r)),
        }
    }
}

/// The slot worker's OAuth side for `/admin/vm/oauth*`.
pub struct ProcessOauthWorker {
    pub rt: Arc<P6Runtime>,
}

#[async_trait]
impl vm2_panel::p10::OauthWorker for ProcessOauthWorker {
    async fn health(&self, vm_id: &str) -> Option<Value> {
        let vm = slot_record(&self.rt.slots.vm_store, vm_id)?;
        let h = self.rt.host.supervisor.health(&vm, 3000).await;
        Some(if h.is_null() {
            json!({ "ok": false, "error": "kernel_unreachable" })
        } else {
            h
        })
    }

    async fn refresh(&self, vm_id: &str) -> Value {
        let Some(vm) = slot_record(&self.rt.slots.vm_store, vm_id) else {
            return json!({
                "ok": false,
                "vm_id": vm_id,
                "error": { "code": "vm_not_found", "message": "VM not found" }
            });
        };
        let cx = vm2_panel::handlers::slots::credw::commit::CommitCtx {
            rt: Arc::clone(&self.rt)
                as Arc<dyn vm2_panel::handlers::slots::credw::port::SlotCredRuntime>,
            lc: Arc::clone(&self.rt.slots.lifecycle),
            oauth: Arc::clone(&self.rt.slots.refresh),
            clock: Arc::new(|| vm2_jscompat::time::now_millis() as i64),
            import_retry_ms: 100,
        };
        vm2_panel::handlers::slots::credw::refresh::refresh_slot_for_admin(&cx, vm_id, &vm).await
    }
}

#[test]
fn host_cpu_load_prefers_online_cpus_over_process_parallelism() {
    let parallelism = || 2;
    assert_eq!(cpu_stats_for_load(1.64, 8, parallelism), (8.0, 20.5));
    assert_eq!(cpu_stats_for_load(1.64, -1, parallelism), (2.0, 82.0));
}

#[test]
fn host_memory_pressure_carries_the_ratio_the_panel_prints() {
    use vm2_slot::jscompat_local::json::JsValue;
    struct NoNodes;
    impl vm2_slotjobs::world::NodeHooks for NoNodes {}
    let routing: Arc<JsValue> = Arc::new(vm2_slot::json_bridge::from_serde(&json!({
        "host_memory_pressure": { "enabled": true }
    })));
    let hm = HostMemoryPressure::new(
        Arc::new(move || routing.clone()),
        Arc::new(|| Some((100.0, 5.0))),
        Arc::new(NoNodes),
        Arc::new(|| 1_800_000_000_000),
    );
    hm.refresh();
    assert_eq!(
        host_stats(std::time::Instant::now(), Some(&hm))["memory_pressure"],
        json!({ "level": "critical", "ratio": 0.05 })
    );
}

#[cfg(test)]
mod codex_routing_summary_tests {
    use super::*;
    use crate::cp_wire::panel::{FileLegacySlots, SlotRecordsDirectory};
    use vm2_panel::p10::LegacySlots;
    use vm2_panel::services::SlotDirectory;
    use vm2_slot::jscompat_local::json::JsObject;
    use vm2_slot::util::SystemClock;
    use vm2_slot::vm_file::VmStore;

    #[tokio::test]
    async fn slot_directories_and_legacy_slots_propagate_codex_routing_quota() {
        let dir = std::env::temp_dir().join(format!(
            "kin-p10live-codex-routing-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        let store = Arc::new(VmStore::new(
            dir.to_string_lossy().to_string(),
            Arc::new(SystemClock),
        ));
        let mut vm = JsObject::new();
        vm.set("id", "vm-cx-dir");
        vm.set("platform", "openai");
        vm.set("codex_kernel", true);
        vm.set("runtime", JsObject::new().with("type", "host"));
        store.write("vm-cx-dir", &vm).unwrap();

        let routing: Arc<dyn Fn() -> Value + Send + Sync> = Arc::new(|| {
            json!({
                "codex": {
                    "quota": {
                        "max_sessions": 7,
                        "max_concurrency": 3,
                    }
                }
            })
        });

        let slot_dir = SlotRecordsDirectory {
            vm_store: store.clone(),
            routing: routing.clone(),
            store: None,
        };
        let views = slot_dir.list_views().await;
        assert_eq!(views.len(), 1);
        assert_eq!(views[0]["max_sessions"], json!(7));
        assert_eq!(views[0]["scheduling_inherited"]["max_sessions"], json!(7));
        assert_eq!(views[0]["quota_policy"]["max_sessions"], json!(7));

        let legacy = FileLegacySlots {
            vm_store: store,
            project_root: dir.clone(),
            routing,
            store: None,
        };
        let list = legacy.list().await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["max_sessions"], json!(7));

        let one = legacy.summary("vm-cx-dir").await.expect("summary exists");
        assert_eq!(one["max_sessions"], json!(7));
        assert_eq!(one["quota_policy"]["max_sessions"], json!(7));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panel_seat_ids_are_opaque_and_parent_links_still_match() {
        let rows = live_seat_sessions(&json!({"sessions":[
            {"session_id":"fake-private-root", "is_primary":true},
            {"session_id":"fake-private-child", "parent_session_id":"fake-private-root"}
        ]}));
        assert!(!json!(rows).to_string().contains("fake-private"));
        assert_eq!(rows[0]["session_id"], rows[1]["parent_session_id"]);
        assert_ne!(rows[0]["session_id"], rows[1]["session_id"]);
        assert!(rows[0]["parent_session_id"].is_null());
    }

    #[test]
    fn primary_limit_bounds_live_denominator() {
        let row = build_seat_entry(
            &json!({"max_sessions":6,"max_primary_sessions":2,
            "max_subagents_per_session":3,"active_sessions":2}),
            None,
            "anthropic",
        );
        assert_eq!(row["seats_used"], 2);
        assert_eq!(row["seats_max"], 2);
    }

    #[test]
    fn seat_snapshot_exports_weight_tier_rpm_and_gemini_sessions() {
        let live = json!({
            "global_queue_depth": 0,
            "queue_max": 50,
            "pools": [],
            "nodes": [
                {
                    "node_key": "codex_vm:vm-c1",
                    "node_type": "codex_vm",
                    "node_id": "vm-c1",
                    "schedulable": true,
                    "in_flight": 1,
                    "active_sessions": 2,
                    "max_sessions": 6,
                    "max_concurrency": 4,
                    "session_queue_depth": 1,
                    "recent_rpm": 11,
                    "weight_tier": 6,
                    "sessions": [
                        { "session_id": "s1", "inflight": 1, "is_primary": true, "held_until_ms": null },
                        { "session_id": "s2", "inflight": 0, "is_primary": true, "held_until_ms": 999999 }
                    ]
                },
                {
                    "node_key": "gemini_env:gem-1",
                    "node_type": "gemini_env",
                    "node_id": "gem-1",
                    "schedulable": true,
                    "in_flight": 2,
                    "active_sessions": 3,
                    "effective_max_concurrency": 10,
                    "max_concurrency": 20,
                    "session_queue_depth": 1,
                    "recent_rpm": 8,
                    "weight_tier": 4,
                    "sessions": [
                        { "session_id": "gs1", "inflight": 2, "is_primary": true, "held_until_ms": null }
                    ]
                }
            ]
        });
        let snap = seat_snapshot(Some(&live), 50.0);
        assert_eq!(snap["codex_seats"]["vm-c1"]["seats_used"], json!(2));
        assert_eq!(snap["codex_seats"]["vm-c1"]["inflight"], json!(1));
        assert_eq!(snap["codex_seats"]["vm-c1"]["rpm"], json!(11));
        assert_eq!(snap["codex_seats"]["vm-c1"]["weight_tier"], json!(6));
        assert_eq!(
            snap["codex_seats"]["vm-c1"]["sessions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(snap["gemini_seats"]["gem-1"]["inflight"], json!(2));
        assert_eq!(snap["gemini_seats"]["gem-1"]["active_sessions"], json!(3));
        assert_eq!(snap["gemini_seats"]["gem-1"]["rpm"], json!(8));
        assert_eq!(snap["gemini_seats"]["gem-1"]["weight_tier"], json!(4));
        assert_eq!(snap["gemini_seats"]["gem-1"]["queue_depth"], json!(1));
    }

    #[test]
    fn seat_snapshot_projects_live_subagent_counts_and_cap() {
        let live = json!({
            "pools": [],
            "nodes": [
                {
                    "node_key": "claude_vm:vm-1",
                    "node_type": "claude_vm",
                    "node_id": "vm-1",
                    "schedulable": true,
                    "in_flight": 4,
                    "online_sessions": 1,
                    "held_sessions": 0,
                    "active_sessions": 1,
                    "max_sessions": 4,
                    "max_concurrency": 8,
                    "effective_max_concurrency": 7,
                    "max_subagents_per_session": 3,
                    "sessions": [
                        {
                            "session_id": "p1",
                            "inflight": 1,
                            "is_primary": true,
                            "subagents_running": 3,
                            "subagents_queued": 2,
                            "held_until_ms": null
                        }
                    ]
                }
            ]
        });
        let snap = seat_snapshot(Some(&live), 50.0);
        let p1 = &snap["seats"]["vm-1"]["sessions"][0];
        assert_eq!(p1["subagents_running"], json!(3));
        assert_eq!(p1["subagents_queued"], json!(2));
        assert_eq!(snap["seats"]["vm-1"]["online_sessions"], 1);
        assert_eq!(snap["seats"]["vm-1"]["held_sessions"], 0);
        assert_eq!(snap["seats"]["vm-1"]["effective_max_concurrency"], 7);
        assert_eq!(p1["subagents_max"], json!(3));
    }
}
