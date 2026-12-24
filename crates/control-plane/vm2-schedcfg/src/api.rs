//! `api_endpoint` nodes (scheduler-runtime.mjs:3436-3483) and their telemetry
//! (`buildApiEndpointTelemetryUpdate`, pool/api-scheduler.mjs:178), over the Node `ep` objects
//! `#queryApiEndpointsPgAsync` (scheduler-runtime.mjs:2946) builds from PG `api_endpoints` +
//! `api_endpoint_keys` + `api_endpoint_models`:
//!
//! `{ id, name, disabled, prefix, kind, protocol, priority, owner_user_id,
//!    max_concurrency, api_key_entries: [{ id, disabled, cooldown_until, cooldown_until_ms }],
//!    models: [{ name, alias }] }`
//!
//! `cooldown_until_ms` is `Date.parse(cooldown_until)` done by the caller (this crate does no
//! date parsing); `NaN` / absent = no cooldown. `max_concurrency` (migration 066) caps both
//! requests and online sessions; null = the default. PG has no `weight` / `max_rpm` columns:
//! Node reads them off `ep` anyway (→ the defaults 10 / null), and so does this port, so a
//! future column lands without code changes.

use crate::claude::{SlotOut, format_node_key};
use crate::js::{Js, clamp_int, n, opt_num, optional_positive_int, prop, to_js_string, truthy};
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::string::js_trim;

/// A channel's request and session cap when none is configured (also the column default).
pub const DEFAULT_MAX_CONCURRENCY: u32 = 20;
/// Highest configurable cap.
pub const MAX_MAX_CONCURRENCY: u32 = 1024;

fn trim_or_empty(v: Js<'_>) -> String {
    if truthy(v) {
        js_trim(&to_js_string(v)).to_owned()
    } else {
        String::new()
    }
}

/// `String(ep?.protocol || ep?.kind || '').trim().toLowerCase()`.
fn proto_of(ep: &Value) -> String {
    let e = Some(ep);
    let raw = crate::js::or(prop(e, "protocol"), prop(e, "kind"));
    trim_or_empty(raw).to_lowercase()
}

/// `normalizeEndpointProvider(ep)` (scheduler-runtime.mjs:1199).
pub fn normalize_endpoint_provider(ep: &Value) -> &'static str {
    match proto_of(ep).as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" | "codex" => "openai",
        "google" | "gemini" => "google",
        _ => "api_custom",
    }
}

/// `normalizeEndpointProtocol(ep)` (scheduler-runtime.mjs:1209).
pub fn normalize_endpoint_protocol(ep: &Value) -> String {
    let p = proto_of(ep);
    match p.as_str() {
        "claude" => "anthropic".into(),
        "gemini" => "google".into(),
        "" => "anthropic".into(),
        _ => p,
    }
}

/// `normalizeEndpointSupportedModels(ep)` (scheduler-runtime.mjs:1219): `alias`, `name`,
/// `upstream_name` of every model plus their `<prefix>/` spellings, case-insensitively unique;
/// empty for `kind` `claude` / `openai` (wildcard, the endpoint routes by its own catalog).
pub fn normalize_endpoint_supported_models(ep: &Value) -> Vec<String> {
    let e = Some(ep);
    let Some(Value::Array(models)) = prop(e, "models") else {
        return Vec::new();
    };
    if models.is_empty() {
        return Vec::new();
    }
    let kind = trim_or_empty(prop(e, "kind")).to_lowercase();
    if kind == "claude" || kind == "openai" {
        return Vec::new();
    }
    let prefix = trim_or_empty(prop(e, "prefix"));
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push = |raw: Js<'_>| {
        let val = trim_or_empty(raw);
        if val.is_empty() {
            return;
        }
        if seen.insert(val.to_lowercase()) {
            out.push(val.clone());
        }
        if !prefix.is_empty() {
            let pref = format!("{prefix}/{val}");
            if seen.insert(pref.to_lowercase()) {
                out.push(pref);
            }
        }
    };
    for m in models {
        let mv = Some(m);
        push(prop(mv, "alias"));
        push(prop(mv, "name"));
        push(prop(mv, "upstream_name"));
    }
    out
}

/// `endpointOwnerId(ep) || PLATFORM_OWNER_SENTINEL`.
fn owner_of(ep: &Value) -> String {
    let o = trim_or_empty(prop(Some(ep), "owner_user_id"));
    if o.is_empty() {
        crate::PLATFORM_OWNER_SENTINEL.to_owned()
    } else {
        o
    }
}

/// The loop body for one endpoint (`i` = its index in the endpoint list, Node's member order).
pub fn build_api_endpoint_node(ep: &Value, i: usize) -> Option<SlotOut> {
    let e = Some(ep);
    let node_id = trim_or_empty(prop(e, "id"));
    if node_id.is_empty() {
        return None;
    }
    let node_key = format_node_key("api_endpoint", &node_id);
    let max_conc = clamp_int(
        prop(e, "max_concurrency"),
        1.0,
        f64::from(MAX_MAX_CONCURRENCY),
        f64::from(DEFAULT_MAX_CONCURRENCY),
    );
    let weight_tier = clamp_int(prop(e, "priority"), 1.0, 10.0, 5.0);
    let sub_weight = clamp_int(prop(e, "weight"), 1.0, 1000.0, 10.0);
    let enabled = !truthy(prop(e, "disabled"));

    let mut node = Map::new();
    node.insert("node_key".into(), json!(node_key));
    node.insert("node_type".into(), json!("api_endpoint"));
    node.insert("node_id".into(), json!(node_id));
    node.insert("provider".into(), json!(normalize_endpoint_provider(ep)));
    node.insert("protocol".into(), json!(normalize_endpoint_protocol(ep)));
    node.insert("owner_id".into(), json!(owner_of(ep)));
    node.insert("plan_tier".into(), json!("payg"));
    node.insert("weight_tier_mode".into(), json!("manual"));
    node.insert("weight_tier".into(), n(weight_tier));
    node.insert("auto_weight_tier".into(), Value::Null);
    node.insert("sub_weight".into(), n(sub_weight));
    node.insert(
        "supported_models".into(),
        json!(normalize_endpoint_supported_models(ep)),
    );
    node.insert(
        "capacity".into(),
        json!({
            "max_concurrency": n(max_conc),
            "max_sessions": n(max_conc),
            "max_primary_sessions": null,
            "max_subagents_per_session": null,
            "max_rpm": opt_num(optional_positive_int(prop(e, "max_rpm"))),
        }),
    );
    node.insert("enabled".into(), json!(enabled));
    let member = json!({
        "node_key": node_key,
        "node_type": "api_endpoint",
        "node_id": node_id,
        "enabled": enabled,
        "member_role": "active",
        "weight_tier_override": null,
        "sub_weight_override": null,
        "member_order": i,
    });
    Some(SlotOut {
        node: Value::Object(node),
        member,
        auto_tier_part: None,
    })
}

/// `keyReady(key, now, disableCooling)` (pool/api-scheduler.mjs:137).
fn key_ready(key: &Value, now: f64, disable_cooling: bool) -> bool {
    let k = Some(key);
    if !truthy(k) || truthy(prop(k, "disabled")) {
        return false;
    }
    if disable_cooling || !truthy(prop(k, "cooldown_until")) {
        return true;
    }
    // `Date.parse(key.cooldown_until) <= now`: NaN compares false.
    cooldown_ms(key).is_some_and(|until| until <= now)
}

fn cooldown_ms(key: &Value) -> Option<f64> {
    key.get("cooldown_until_ms")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite())
}

/// `evaluateEndpointKeyHealth(ep, now)` → `(enabled, ready, earliest cooldown)` (:144).
fn endpoint_key_health(ep: &Value, now: f64) -> (usize, usize, Option<f64>) {
    let e = Some(ep);
    let Some(Value::Array(entries)) = prop(e, "api_key_entries") else {
        return (1, 1, None);
    };
    if entries.is_empty() {
        let legacy = truthy(prop(e, "api_key"));
        return (usize::from(legacy), usize::from(legacy), None);
    }
    let disable_cooling = truthy(prop(e, "disable_cooling"));
    let enabled: Vec<&Value> = entries
        .iter()
        .filter(|k| truthy(Some(k)) && !truthy(prop(Some(k), "disabled")))
        .collect();
    let ready = enabled
        .iter()
        .filter(|k| key_ready(k, now, disable_cooling))
        .count();
    let mut earliest: Option<f64> = None;
    if ready == 0 && !enabled.is_empty() && !disable_cooling {
        for k in &enabled {
            if !truthy(prop(Some(k), "cooldown_until")) {
                continue;
            }
            if let Some(until) = cooldown_ms(k).filter(|u| *u > now) {
                earliest = Some(earliest.map_or(until, |e| e.min(until)));
            }
        }
    }
    (enabled.len(), ready, earliest)
}

/// `buildApiEndpointTelemetryUpdate(ep, now)` (pool/api-scheduler.mjs:178). It carries no dynamic
/// quota field, so the `omitApiDynamic` deletions of `buildTelemetryBatch` never change it.
pub fn api_endpoint_telemetry_update(ep: &Value, now: f64) -> Option<Value> {
    let e = Some(ep);
    let node_id = trim_or_empty(prop(e, "id"));
    if node_id.is_empty() {
        return None;
    }
    let disabled = truthy(prop(e, "disabled"));
    let (enabled_count, ready_count, earliest) = endpoint_key_health(ep, now);
    let schedulable = !disabled && ready_count > 0;
    let reason: Value = if disabled {
        json!("disabled")
    } else if enabled_count == 0 {
        json!("no_api_key")
    } else if ready_count == 0 {
        json!("no_ready_api_key")
    } else {
        Value::Null
    };
    let cooling = !disabled && ready_count == 0 && earliest.is_some();
    Some(json!({
        "node_key": format_node_key("api_endpoint", &node_id),
        "schedulable": schedulable,
        "unschedulable_reason": reason,
        "active_hours_ok": true,
        "host_memory_pressure": false,
        "proxy_ready": true,
        "crag_license_ok": true,
        "external_in_flight": 0,
        "temp_unschedulable_until_ms": if cooling { opt_num(earliest) } else { json!(0) },
        "temp_unschedulable_reason": if cooling { json!("all_api_keys_cooling") } else { Value::Null },
    }))
}
