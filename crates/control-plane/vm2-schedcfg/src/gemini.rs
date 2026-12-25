//! One `gemini_env` node + its virtual-pool member (scheduler-runtime.mjs:3225-3279).
//!
//! The node key is `gemini_env:<id>` (`formatNodeKey('gemini_env', id)`), the form vm2-gemini's
//! dispatch (G3, `dispatch.rs` `format!("gemini_env:{id}")`) puts in `allowed_node_keys` /
//! `exclude_nodes`; an environment without an owner gets the `__platform__` owner, the sentinel
//! G3's `owner_id_for_rust_scope(OwnerScope::Platform)` sends for platform keys.

use crate::claude::format_node_key;
use crate::js::{Js, clamp_int, coalesce, is_nullish, n, opt_num, prop, to_js_string, truthy};
use crate::tier::gemini_schedule_level_at;
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::string::js_trim;

/// `DEFAULT_GEMINI_WEIGHT` (gemini/slot-prefs.mjs:19).
pub const DEFAULT_GEMINI_WEIGHT: f64 = 10.0;

/// `String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()`.
pub fn env_node_id(env: &Value) -> String {
    let e = Some(env);
    let raw = coalesce(&[prop(e, "id"), prop(e, "env_id"), prop(e, "name")]);
    if is_nullish(raw) {
        String::new()
    } else {
        js_trim(&to_js_string(raw)).to_owned()
    }
}

/// `env?.enabled !== false && env?.disabled !== true && env?.auth_state !== 'disabled'`.
pub fn env_enabled(env: &Value) -> bool {
    let e = Some(env);
    prop(e, "enabled") != Some(&Value::Bool(false))
        && prop(e, "disabled") != Some(&Value::Bool(true))
        && prop(e, "auth_state").and_then(Value::as_str) != Some("disabled")
}

/// `#geminiTurnBinding(env)` (scheduler-runtime.mjs:2865): `{ api_key: true, resources: [] }` for
/// an API-key environment, else `{ resources: [] }`.
pub fn gemini_turn_binding(env: &Value) -> Value {
    let mut binding = json!({ "resources": [] });
    if env.get("auth_method").and_then(Value::as_str) == Some("api_key") {
        binding["api_key"] = Value::Bool(true);
    }
    if let Some(generation) = env.get("credential_generation") {
        binding["credential_generation"] = generation.clone();
    }
    binding
}

pub struct GeminiCtx<'a> {
    pub prefs: &'a Map<String, Value>,
    pub owners: Option<&'a [(String, String)]>,
    pub now: f64,
    pub reset_priority: bool,
    pub routing: &'a Value,
    pub default_primary_sessions: Option<f64>,
    pub default_subagents: Option<f64>,
}

pub struct EnvOut {
    pub node: Value,
    pub member: Value,
    pub auto_tier_part: Option<String>,
}

/// `normalizeOwnerId(id)`: `String(id || '').trim() || null`.
fn normalize_owner_id(v: Js<'_>) -> Option<String> {
    if !truthy(v) {
        return None;
    }
    let s = js_trim(&to_js_string(v)).to_owned();
    (!s.is_empty()).then_some(s)
}

/// The loop body for `geminiEnvs[i]`. `allowlist` = `geminiEnvModelAllowlists(geminiEnvs).get(id)`
/// (`None` = the environment stays a wildcard).
pub fn build_gemini_node(
    env: &Value,
    i: usize,
    ctx: &GeminiCtx<'_>,
    allowlist: Option<&[String]>,
    live_reset_7d_ms: Option<f64>,
) -> Option<EnvOut> {
    let node_id = env_node_id(env);
    if node_id.is_empty() {
        return None;
    }
    let e = Some(env);
    let node_key = format_node_key("gemini_env", &node_id);
    let pref = ctx.prefs.get(&node_id).filter(|p| truthy(Some(p)));
    // `env?.owner_user_id ?? geminiOwnerMap?.get?.(node_id)`; the map keeps the last row per id.
    let mapped = ctx.owners.and_then(|o| {
        o.iter()
            .rev()
            .find(|(id, _)| id == &node_id)
            .map(|(_, owner)| Value::String(owner.clone()))
    });
    let owner_src = if is_nullish(prop(e, "owner_user_id")) {
        mapped.as_ref()
    } else {
        prop(e, "owner_user_id")
    };
    let owner =
        normalize_owner_id(owner_src).unwrap_or_else(|| crate::PLATFORM_OWNER_SENTINEL.to_owned());
    let defaults =
        vm2_core::routing::capacity::row(ctx.routing, vm2_core::routing::capacity::gemini_key(env));
    let limit = |key: &str, marker: &str, max| {
        let own = prop(e, key).filter(|_| prop(e, marker) != Some(&Value::Bool(false)));
        clamp_int(
            own.or_else(|| prop(pref, key)),
            1.0,
            max,
            defaults[key].as_f64().expect("validated capacity"),
        )
    };
    let max_conc = limit("max_concurrency", "concurrency_override", 64.0);
    let max_sessions = limit("max_sessions", "max_sessions_override", 256.0);
    let (level, auto) =
        gemini_schedule_level_at(e, pref, live_reset_7d_ms, ctx.now, ctx.reset_priority);
    let auto_reset = auto && ctx.reset_priority;
    let auto_tier_part =
        auto_reset.then(|| format!("{node_key}:{}", to_js_string(Some(&n(level)))));
    let sub_weight = clamp_int(
        coalesce(&[prop(pref, "weight"), prop(e, "weight")]),
        1.0,
        100.0,
        DEFAULT_GEMINI_WEIGHT,
    );
    let enabled = env_enabled(env);
    let plan_tier = if truthy(prop(e, "plan_tier")) {
        prop(e, "plan_tier").cloned().unwrap_or(Value::Null)
    } else if truthy(prop(e, "tier")) {
        prop(e, "tier").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut node = Map::new();
    node.insert("node_key".into(), json!(node_key));
    node.insert("node_type".into(), json!("gemini_env"));
    node.insert("node_id".into(), json!(node_id));
    node.insert("provider".into(), json!("google"));
    node.insert("protocol".into(), json!("google"));
    node.insert("owner_id".into(), json!(owner));
    node.insert("plan_tier".into(), plan_tier);
    node.insert(
        "weight_tier_mode".into(),
        json!(if auto_reset { "auto7d_reset" } else { "manual" }),
    );
    node.insert(
        "weight_tier".into(),
        n(clamp_int(
            Some(&n(level)),
            1.0,
            10.0,
            if auto { 1.0 } else { 5.0 },
        )),
    );
    node.insert(
        "auto_weight_tier".into(),
        if auto_reset {
            n(clamp_int(Some(&n(level)), 1.0, 7.0, 1.0))
        } else {
            Value::Null
        },
    );
    node.insert("sub_weight".into(), n(sub_weight));
    node.insert("supported_models".into(), json!([]));
    // v203: `...(geminiAllowlists.has(node_id) ? { model_allowlist } : {})` (:3411).
    if let Some(list) = allowlist {
        node.insert("model_allowlist".into(), json!(list));
    }
    node.insert(
        "capacity".into(),
        json!({
            "max_concurrency": n(max_conc),
            "max_sessions": n(max_sessions),
            "max_primary_sessions": opt_num(ctx.default_primary_sessions),
            "max_subagents_per_session": opt_num(ctx.default_subagents),
            "max_rpm": null,
            "sticky_overflow": vm2_core::routing::capacity::overflow(&defaults),
        }),
    );
    node.insert("enabled".into(), json!(enabled));
    let node = Value::Object(node);
    let member = json!({
        "node_key": node_key,
        "node_type": "gemini_env",
        "node_id": node_id,
        "enabled": enabled,
        "member_role": "active",
        "weight_tier_override": null,
        "sub_weight_override": null,
        "member_order": i,
    });
    Some(EnvOut {
        node,
        member,
        auto_tier_part,
    })
}
