//! Auto-placement settings and the memory each slot reserves for capacity planning.

use serde_json::{Map, Value, json};
use vm2_slot::capacity::{
    memory_mib, resources_for_slots, slot_capacity_config, slot_creation_limits, slot_memory,
    slot_plan_of,
};
use vm2_slot::engine::CragOpts;
use vm2_slot::env::SlotEnv;
use vm2_slot::kind::{RuntimeKind, is_codex_vm, is_kvm_runtime, runtime_kind};

use crate::js::to_js;

pub const MAX_COMMIT_RATIO_LIMIT: f64 = 3.0;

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
