//! Pools, quota policies and the global prompt policy of `buildConfigSnapshot`
//! (scheduler-runtime.mjs:3330-3612).

use crate::js::{
    Js, clamp_int, coalesce, is_finite_number, is_nullish, is_true, n, not_false, prop,
    to_js_string, to_number, truthy,
};
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::string::js_trim;

pub const VIRTUAL_CLAUDE: &str = "__virtual_claude__";
pub const VIRTUAL_CODEX: &str = "__virtual_codex__";
pub const VIRTUAL_GEMINI: &str = "__virtual_gemini__";
pub const VIRTUAL_API: &str = "__virtual_api__";
pub const VIRTUAL_ALL: &str = "__virtual_all__";

fn s(v: &str) -> Value {
    Value::String(v.to_owned())
}

/// `String(v ?? '').trim().toLowerCase()`.
fn lower_nullish(v: Js<'_>) -> String {
    if is_nullish(v) {
        String::new()
    } else {
        js_trim(&to_js_string(v)).to_lowercase()
    }
}

/// `normalizeProviderScope(scope)` (scheduler-pools-repo.mjs:56; default `mixed`).
pub fn normalize_provider_scope(scope: Js<'_>) -> String {
    let raw = if is_nullish(scope) {
        "mixed".to_owned()
    } else {
        js_trim(&to_js_string(scope)).to_lowercase()
    };
    if raw == "gemini" {
        return "google".into();
    }
    if raw.is_empty() { "mixed".into() } else { raw }
}

/// `mainPoolForProviderScope(scope)` (:818).
pub fn main_pool_for_provider_scope(scope: &str) -> Option<&'static str> {
    match js_trim(scope).to_lowercase().as_str() {
        "anthropic" | "claude" => Some("anthropic"),
        "openai" | "codex" => Some("openai"),
        "google" | "gemini" => Some("google"),
        _ => None,
    }
}

/// `defaultSystemPromptModeForProvider(scope)` (scheduler-pools-repo.mjs:68).
fn default_system_prompt_mode_for_provider(scope: &str) -> &'static str {
    match normalize_provider_scope(Some(&s(scope))).as_str() {
        "openai" | "google" => "passthrough",
        _ => "inherit_global",
    }
}

/// Canonical optional strategy parser: `fill`, `cache_first`, and `balanced` aliases return
/// `Some(canonical)`; `null`, `""`, `"inherit"`, and unrecognized tokens return `None`.
fn normalize_optional_pool_strategy(raw: Js<'_>) -> Option<String> {
    let v = match raw {
        Some(Value::String(x)) => js_trim(x).to_lowercase(),
        _ => String::new(),
    };
    match v.as_str() {
        "fill" => Some("fill".into()),
        "cache_first" => Some("cache_first".into()),
        "balanced" | "least_inflight_swrr" | "round_robin" => Some("balanced".into()),
        _ => None,
    }
}

/// `normalizePoolStrategy(raw, fallback)` (pool-scheduler.mjs:61).
pub fn normalize_pool_strategy(raw: Js<'_>, fallback: &str) -> String {
    normalize_optional_pool_strategy(raw).unwrap_or_else(|| fallback.into())
}

/// `normalizeIntraTierStrategy(raw, fallback)` (:828). `"inherit"` / `""` / `null` fall back to
/// the caller-resolved scope strategy (`fallback`).
fn normalize_intra_tier_strategy(raw: Js<'_>, fallback: &str) -> String {
    let v = match raw {
        Some(Value::String(x)) => js_trim(x).to_lowercase(),
        _ => String::new(),
    };
    if v == "ordered" {
        return "ordered".into();
    }
    if v.is_empty() || v == "inherit" {
        return fallback.into();
    }
    normalize_pool_strategy(Some(&s(&v)), fallback)
}

/// `Boolean(Number(x))`-free reads: pool rows are already typed (`rowToPool`).
fn bool_of(v: Js<'_>) -> bool {
    truthy(v)
}

/// One DB pool (`p` = a `rowToPool` object with `members`) → pool config JSON.
pub fn map_db_pool(p: &Value, pool_routing: Js<'_>, vcfg: &VirtualCfg) -> Value {
    let pv = Some(p);
    let members: Vec<Value> = match prop(pv, "members") {
        Some(Value::Array(ms)) => ms
            .iter()
            .enumerate()
            .map(|(idx, m)| {
                let mv = Some(m);
                let node_type = prop(mv, "node_type");
                let node_id = prop(mv, "node_id");
                let key = crate::claude::format_node_key(
                    &if is_nullish(node_type) { String::new() } else { to_js_string(node_type) },
                    &if is_nullish(node_id) { String::new() } else { to_js_string(node_id) },
                );
                let order = to_number(prop(mv, "member_order"));
                let mut member = json!({
                    "node_key": key,
                    "node_type": node_type.cloned().unwrap_or(Value::Null),
                    "node_id": to_js_string(node_id),
                    "enabled": not_false(prop(mv, "enabled")),
                    "member_role": if prop(mv, "member_role").and_then(Value::as_str) == Some("standby") { "standby" } else { "active" },
                    "weight_tier_override": if node_type.and_then(Value::as_str) == Some("codex_vm") || is_nullish(prop(mv, "weight_tier_override")) { Value::Null } else { n(clamp_int(prop(mv, "weight_tier_override"), 1.0, 10.0, 5.0)) },
                    "sub_weight_override": if is_nullish(prop(mv, "sub_weight_override")) { Value::Null } else { n(clamp_int(prop(mv, "sub_weight_override"), 1.0, 1000.0, 10.0)) },
                    "member_order": if order.is_finite() { n(order) } else { n(idx as f64) },
                });
                // 032: `...(m.prompt_mask_override === 'on' || m.prompt_mask_override === 'off' ? {..} : {})`
                // (scheduler-runtime.mjs:3499). Only the member row is read: the slot-level
                // `vms.prompt_mask_override` is resolved by the data plane after member > pool
                // (`resolve_effective_prompt_mask_enabled`), never folded into the snapshot.
                if let Some(mask @ ("on" | "off")) =
                    prop(mv, "prompt_mask_override").and_then(Value::as_str)
                {
                    if let Value::Object(mm) = &mut member {
                        mm.insert("prompt_mask_override".into(), s(mask));
                    }
                }
                member
            })
            .collect(),
        _ => Vec::new(),
    };
    let provider_scope = normalize_provider_scope(prop(pv, "provider_scope"));
    let main_pool = main_pool_for_provider_scope(&provider_scope);
    let raw_idle = coalesce(&[
        prop(pv, "unbound_idle_first_window_seconds").filter(|value| value.as_str() != Some("")),
        prop(pool_routing, "unbound_idle_first_window_seconds"),
    ]);
    let has_idle = !is_nullish(raw_idle)
        && raw_idle.and_then(Value::as_str) != Some("")
        && is_finite_number(raw_idle);
    let id = to_js_string(prop(pv, "id"));
    let or_id = |k: &str| {
        let v = prop(pv, k);
        if truthy(v) {
            to_js_string(v)
        } else {
            id.clone()
        }
    };
    let str_or = |k: &str, d: &str| -> Value {
        let v = prop(pv, k);
        if truthy(v) {
            v.cloned().unwrap_or(Value::Null)
        } else {
            s(d)
        }
    };
    let mut m = Map::new();
    m.insert("id".into(), s(&id));
    m.insert("slug".into(), s(&or_id("slug")));
    m.insert("name".into(), s(&or_id("name")));
    m.insert("enabled".into(), json!(not_false(prop(pv, "enabled"))));
    m.insert(
        "exclusive_members".into(),
        json!(bool_of(prop(pv, "exclusive_members"))),
    );
    m.insert("provider_scope".into(), s(&provider_scope));
    if let Some(mp) = main_pool {
        m.insert("main_pool".into(), s(mp));
    }
    m.insert(
        "plan_tags".into(),
        match prop(pv, "plan_tags") {
            Some(Value::Array(t)) => {
                Value::Array(t.iter().map(|x| s(&to_js_string(Some(x)))).collect())
            }
            _ => json!([]),
        },
    );
    m.insert("pool_role".into(), str_or("pool_role", "standard"));
    let so = to_number(prop(pv, "sort_order"));
    m.insert("sort_order".into(), n(if so.is_nan() { 0.0 } else { so }));
    m.insert(
        "fallback_pool_id".into(),
        if truthy(prop(pv, "fallback_pool_id")) {
            prop(pv, "fallback_pool_id").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    );
    m.insert(
        "allow_cross_prompt_fallback".into(),
        json!(bool_of(prop(pv, "allow_cross_prompt_fallback"))),
    );
    m.insert(
        "intra_tier_strategy".into(),
        s(&normalize_intra_tier_strategy(
            prop(pv, "intra_tier_strategy"),
            vcfg.strategy_for_scope(&provider_scope),
        )),
    );
    let ci = |k: &str, lo: f64, hi: f64, d: f64| n(clamp_int(prop(pv, k), lo, hi, d));
    m.insert(
        "session_queue_max".into(),
        ci("session_queue_max", 1.0, 128.0, 16.0),
    );
    m.insert(
        "session_queue_timeout_ms".into(),
        ci("session_queue_timeout_ms", 1000.0, 300_000.0, 60_000.0),
    );
    m.insert(
        "queue_wait_ms".into(),
        ci("queue_wait_ms", 0.0, 600_000.0, 15_000.0),
    );
    m.insert("queue_max".into(), ci("queue_max", 1.0, 999.0, 50.0));
    m.insert(
        "machine_sticky_enabled".into(),
        json!(not_false(prop(pv, "machine_sticky_enabled"))),
    );
    m.insert(
        "machine_ttl_seconds".into(),
        ci("machine_ttl_seconds", 60.0, 2_592_000.0, 604_800.0),
    );
    m.insert(
        "session_sticky_enabled".into(),
        json!(not_false(prop(pv, "session_sticky_enabled"))),
    );
    m.insert(
        "session_ttl_seconds".into(),
        ci("session_ttl_seconds", 60.0, 604_800.0, 86_400.0),
    );
    m.insert(
        "session_busy_wait_ms".into(),
        ci("session_busy_wait_ms", 0.0, 30_000.0, 5_000.0),
    );
    m.insert(
        "session_overflow_policy".into(),
        str_or("session_overflow_policy", "wait_then_spill"),
    );
    // No column of its own: a pool of one vendor follows the vendor, a mixed one the defaults.
    if let Some(vendor) = main_pool {
        for key in STICKY_ESCAPE_KEYS {
            m.insert(key.into(), vcfg.policies[vendor]["session"][key].clone());
        }
    }
    if let Some(mode) = prop(pv, "reject_foreign_session").and_then(Value::as_str) {
        m.insert("reject_foreign_session".into(), s(mode));
    }
    m.insert(
        "unbound_idle_first_window_seconds".into(),
        if has_idle {
            n(clamp_int(raw_idle, 0.0, 86_400.0, 300.0))
        } else {
            n(300.0)
        },
    );
    m.insert(
        "system_prompt_mode".into(),
        if truthy(prop(pv, "system_prompt_mode")) {
            prop(pv, "system_prompt_mode")
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            s(default_system_prompt_mode_for_provider(&provider_scope))
        },
    );
    m.insert(
        "system_prompt_preset".into(),
        str_or("system_prompt_preset", "official_full"),
    );
    m.insert(
        "system_prompt_text".into(),
        s(&if truthy(prop(pv, "system_prompt_text")) {
            to_js_string(prop(pv, "system_prompt_text"))
        } else {
            String::new()
        }),
    );
    m.insert(
        "client_system_policy".into(),
        str_or("client_system_policy", "prepend_pool"),
    );
    m.insert(
        "jev_profile".into(),
        str_or("jev_profile", "inherit_global"),
    );
    if let Some(Value::Array(caps)) = prop(pv, "required_runtime_capabilities") {
        let list: Vec<Value> = caps
            .iter()
            .map(|c| to_js_string(Some(c)))
            .filter(|c| !c.is_empty())
            .map(Value::String)
            .collect();
        m.insert("required_runtime_capabilities".into(), Value::Array(list));
    }
    if prop(pv, "image_model_rules_invalid") == Some(&Value::Bool(true)) {
        m.insert("image_model_rules_invalid".into(), Value::Bool(true));
    }
    // 031: `...(Array.isArray(p.allowed_models) ? { allowed_models: trimmed non-empty } : {})`.
    if let Some(Value::Array(models)) = prop(pv, "allowed_models") {
        let list: Vec<Value> = models
            .iter()
            .map(|x| {
                if truthy(Some(x)) {
                    js_trim(&to_js_string(Some(x))).to_owned()
                } else {
                    String::new()
                }
            })
            .filter(|x| !x.is_empty())
            .map(Value::String)
            .collect();
        m.insert("allowed_models".into(), Value::Array(list));
    }
    // 032: `prompt_mask_mode: on | off | inherit`.
    m.insert(
        "prompt_mask_mode".into(),
        s(match prop(pv, "prompt_mask_mode").and_then(Value::as_str) {
            Some(mode @ ("on" | "off")) => mode,
            _ => "inherit",
        }),
    );
    // 068: `thinking_signature_replace_mode: on | off | inherit` (effective on `zero_inject` pools).
    m.insert(
        "thinking_signature_replace_mode".into(),
        s(
            match prop(pv, "thinking_signature_replace_mode").and_then(Value::as_str) {
                Some(mode @ ("on" | "off")) => mode,
                _ => "inherit",
            },
        ),
    );
    m.insert("members".into(), Value::Array(members));
    Value::Object(m)
}

/// When a session leaves an account that turned slow or failing.
const STICKY_ESCAPE_KEYS: [&str; 4] = [
    "sticky_escape_enabled",
    "sticky_escape_ttft_ms",
    "sticky_escape_error_rate",
    "sticky_escape_cooldown_ms",
];

/// Materialized defaults. Mixed user pools retain their migration-time values.
pub struct VirtualCfg {
    policies: Value,
    mixed: Value,
    idle_first: f64,
}

impl VirtualCfg {
    pub fn from_routing(routing: &Value) -> Self {
        let mut policies = json!({});
        for name in vm2_core::routing::vendors::NAMES {
            policies[name] = if let Some(policy) = routing.get("vendors").and_then(|v| v.get(name))
            {
                json!({"scheduler":policy["scheduler"],"session":policy["session"]})
            } else {
                vm2_core::routing::vendors::legacy_policy(routing, name)
            };
        }
        let mixed = routing
            .get("mixed_pool_defaults")
            .unwrap_or(&policies["anthropic"]["scheduler"])
            .clone();
        let raw_idle = routing.pointer("/pool/unbound_idle_first_window_seconds");
        let idle_first = if !is_nullish(raw_idle)
            && raw_idle.and_then(Value::as_str) != Some("")
            && is_finite_number(raw_idle)
        {
            clamp_int(raw_idle, 0.0, 86_400.0, 300.0)
        } else {
            300.0
        };
        Self {
            policies,
            mixed,
            idle_first,
        }
    }

    pub fn scheduler(&self, scope: &str) -> &Value {
        match main_pool_for_provider_scope(scope) {
            Some(provider) => &self.policies[provider]["scheduler"],
            None => &self.mixed,
        }
    }

    pub fn strategy_for_scope(&self, scope: &str) -> &str {
        self.scheduler(scope)["strategy"]
            .as_str()
            .unwrap_or("balanced")
    }

    /// `makeVirtualPool(id, name, providerScope, promptMode, members, overrides)` (:3514).
    fn make(
        &self,
        id: &str,
        name: &str,
        scope: &str,
        prompt_mode: &str,
        members: Vec<Value>,
    ) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), s(id));
        m.insert("slug".into(), s(id));
        m.insert("name".into(), s(name));
        m.insert("enabled".into(), json!(true));
        m.insert("exclusive_members".into(), json!(false));
        m.insert("provider_scope".into(), s(scope));
        if let Some(mp) = main_pool_for_provider_scope(scope) {
            m.insert("main_pool".into(), s(mp));
        }
        m.insert("plan_tags".into(), json!([]));
        m.insert("pool_role".into(), s("standard"));
        m.insert("sort_order".into(), n(10_000.0));
        m.insert("fallback_pool_id".into(), Value::Null);
        m.insert("allow_cross_prompt_fallback".into(), json!(false));
        // Mixed virtual pools use the matching single-provider settings at acquire time.
        let name = main_pool_for_provider_scope(scope).unwrap_or("anthropic");
        let scheduler = self.scheduler(name);
        let session = &self.policies[name]["session"];
        m.insert(
            "intra_tier_strategy".into(),
            s(self.strategy_for_scope(scope)),
        );
        m.insert(
            "queue_wait_ms".into(),
            scheduler["queue_timeout_ms"].clone(),
        );
        m.insert("queue_max".into(), scheduler["queue_max"].clone());
        m.insert(
            "unbound_idle_first_window_seconds".into(),
            n(self.idle_first),
        );
        m.insert(
            "machine_sticky_enabled".into(),
            session["machine_enabled"].clone(),
        );
        m.insert("session_sticky_enabled".into(), session["enabled"].clone());
        for key in [
            "machine_ttl_seconds",
            "session_ttl_seconds",
            "session_queue_max",
            "session_queue_timeout_ms",
            "session_busy_wait_ms",
            "session_overflow_policy",
        ]
        .into_iter()
        .chain(STICKY_ESCAPE_KEYS)
        {
            m.insert(key.into(), session[key].clone());
        }
        m.insert("system_prompt_mode".into(), s(prompt_mode));
        m.insert("system_prompt_preset".into(), s("official_full"));
        m.insert("system_prompt_text".into(), s(""));
        m.insert("client_system_policy".into(), s("prepend_pool"));
        m.insert("jev_profile".into(), s("inherit_global"));
        m.insert("members".into(), Value::Array(members));
        Value::Object(m)
    }

    /// The five virtual pools in Node's order (:3718-3752). `all` = claude, codex, gemini, api.
    pub fn virtual_pools(
        &self,
        claude: Vec<Value>,
        codex: Vec<Value>,
        gemini: Vec<Value>,
        api: Vec<Value>,
    ) -> Vec<Value> {
        let all: Vec<Value> = claude
            .iter()
            .chain(codex.iter())
            .chain(gemini.iter())
            .chain(api.iter())
            .cloned()
            .collect();
        vec![
            self.make(
                VIRTUAL_CLAUDE,
                "Virtual Legacy Claude",
                "anthropic",
                "inherit_global",
                claude,
            ),
            self.make(
                VIRTUAL_CODEX,
                "Virtual Legacy Codex",
                "openai",
                "passthrough",
                codex,
            ),
            self.make(
                VIRTUAL_GEMINI,
                "Virtual Legacy Gemini",
                "google",
                "passthrough",
                gemini,
            ),
            self.make(
                VIRTUAL_API,
                "Virtual Legacy API",
                "api",
                "inherit_global",
                api,
            ),
            self.make(
                VIRTUAL_ALL,
                "Virtual Legacy All",
                "mixed",
                "inherit_global",
                all,
            ),
        ]
    }
}

// ------------------------------------------------------------------- global prompt policy

fn prompt_policy(mode: &str, preset: &str) -> Value {
    json!({ "mode": mode, "preset": preset, "text": "", "client_system_policy": "prepend_pool" })
}

/// `globalPromptPolicyFromPreset(preset)` (:1090).
fn policy_from_preset(preset: &str) -> Value {
    match preset {
        "zero" => prompt_policy("zero_inject", "zero"),
        "custom" => prompt_policy("custom", "custom"),
        "official" => prompt_policy("official", "official"),
        _ => prompt_policy("official", "official_full"),
    }
}

/// `parsePersonaPreset(value, { fallback, allowCustom: true })` (identity/persona-template.mjs:440).
fn normalize_unified_preset(raw: &str, fallback: Option<&'static str>) -> Option<&'static str> {
    let r = js_trim(raw).to_lowercase();
    match r.as_str() {
        "" | "inherit" | "global" | "default" => fallback,
        "official_full" | "full" | "agent_official" | "official_303" | "303" | "official-303" => {
            Some("official_full")
        }
        "official" | "official_prompt" | "prompt" | "agent_prompt" | "cc_prompt" => {
            Some("official")
        }
        "zero" | "zero_inject" | "0" | "0inject" | "0-inject" => Some("zero"),
        "custom" | "diy" | "manual" => Some("custom"),
        _ => fallback,
    }
}

/// `personaPresetFromLegacyMode(mode)` (identity/persona-template.mjs:514).
fn persona_preset_from_legacy_mode(mode: &str) -> &'static str {
    match js_trim(mode).to_lowercase().as_str() {
        "" => "official_full",
        "official_prompt" | "prompt" | "agent_prompt" | "cc_prompt" => "official",
        "zero" | "zero_inject" | "0inject" | "0-inject" => "zero",
        _ => "custom",
    }
}

/// `resolveGlobalPromptPolicy(routing)` (:1115). `canonicalPersonaCompat` only rewrites the
/// `official_303` spellings of `persona_preset` to `official_full`, which `parsePersonaPreset`
/// already maps the same way.
pub fn resolve_global_prompt_policy(routing: &Value) -> Value {
    let compat = crate::js::path(Some(routing), &["compatibility"]);
    let read = |k: &str| lower_nullish(prop(compat, k));
    let persona = read("persona_preset");
    let crag = read("crag_persona_preset");
    let inject = read("persona_inject");
    let passthrough = || prompt_policy("passthrough", "");
    let is_pass = |x: &str| matches!(x, "none" | "off" | "passthrough");
    if !persona.is_empty() {
        if is_pass(&persona) {
            return passthrough();
        }
        return policy_from_preset(
            normalize_unified_preset(&persona, Some("official_full")).unwrap_or("official_full"),
        );
    }
    if !inject.is_empty() {
        if is_pass(&inject) {
            return passthrough();
        }
        let preset = normalize_unified_preset(&inject, None).unwrap_or_else(|| {
            normalize_unified_preset(
                persona_preset_from_legacy_mode(&inject),
                Some("official_full"),
            )
            .unwrap_or("official_full")
        });
        return policy_from_preset(preset);
    }
    if !crag.is_empty() {
        if is_pass(&crag) {
            return passthrough();
        }
        return policy_from_preset(
            normalize_unified_preset(&crag, Some("official_full")).unwrap_or("official_full"),
        );
    }
    policy_from_preset("official_full")
}

// ----------------------------------------------------------------------------- quota policies

/// `normalizeCredentialHealthPolicy(routing)` (scheduler-runtime.mjs:258): `routing.credential_health`
/// `{ claude, codex, gemini }`, each `off | shadow | enforce` (trimmed, lower-cased), anything else
/// `enforce`. `api_endpoint` nodes have no axis here: the engine maps them to `Off`
/// (`CredentialHealthPolicy::mode_for_node_type`).
pub fn credential_health_policy(routing: &Value) -> Value {
    let raw = match prop(Some(routing), "credential_health") {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let norm = |k: &str| -> &'static str {
        let v = prop(raw, k);
        let s = if truthy(v) {
            js_trim(&to_js_string(v)).to_lowercase()
        } else {
            String::new()
        };
        match s.as_str() {
            "off" => "off",
            "shadow" => "shadow",
            _ => "enforce",
        }
    };
    json!({ "claude": norm("claude"), "codex": norm("codex"), "gemini": norm("gemini") })
}

/// `normalizeOpenAIQuotaPolicy(routing.codex.quota)` → `{ limit_5h, limit_7d }`
/// (pool/openai-quota-policy.mjs:55, non-strict).
pub fn codex_quota(routing: &Value) -> Value {
    let q = crate::js::path(Some(routing), &["codex", "quota"]);
    let src = match q {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let limit = |k: &str| -> f64 {
        // `source[key] ?? default`, then a finite number in [0.3, 1] (clamped), else the default 1.
        match prop(src, k) {
            Some(Value::Number(x)) => match x.as_f64() {
                Some(f) if f.is_finite() => f.clamp(0.3, 1.0),
                _ => 1.0,
            },
            _ => 1.0,
        }
    };
    let mut result = json!({ "limit_5h": n(limit("limit_5h")), "limit_7d": n(limit("limit_7d")) });
    if let Some(value) = prop(src, "new_session_ratio")
        .and_then(Value::as_f64)
        .filter(|v| (0.3..=1.0).contains(v))
    {
        result["new_session_ratio"] = n(value);
    }
    if let Some(value) = prop(src, "daily_session_limit")
        .and_then(Value::as_f64)
        .filter(|v| v.fract() == 0.0 && (1.0..=100000.0).contains(v))
    {
        result["daily_session_limit"] = n(value);
    }
    if let Some(value) = prop(src, "daily_image_limit")
        .and_then(Value::as_f64)
        .filter(|v| v.fract() == 0.0 && (1.0..=100000.0).contains(v))
    {
        result["daily_image_limit"] = n(value);
    }
    if let Some(pg) = prop(src, "prefill_guard").and_then(Value::as_object) {
        result["prefill_guard"] = Value::Object(pg.clone());
    }
    // Optional cap on the in-flight sum across every Codex slot sharing one upstream account.
    // Absent / invalid = off, which keeps the snapshot byte-identical to before.
    if let Some(value) = prop(src, "account_max_concurrency")
        .and_then(Value::as_f64)
        .filter(|v| v.fract() == 0.0 && (1.0..=1024.0).contains(v))
    {
        result["account_max_concurrency"] = n(value);
    }
    result
}

/// `buildAnthropicQuotaPolicy(routing, dailyGateOverride)` (:774).
pub fn anthropic_quota_policy(routing: &Value, daily_gate_override: Option<&Value>) -> Value {
    let r = Some(routing);
    let scheduler = vm2_core::routing::vendors::scheduler(routing, "anthropic");
    let raw_quota = match prop(r, "quota") {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let tiers = vm2_sched_helpers::panel::routing::config::normalize_tiers(prop(r, "tiers"));
    let map_tier = |k: &str| {
        let t = tiers.get(k);
        let num_or0 = |f: &str| {
            let x = to_number(t.and_then(|t| t.get(f)));
            if x == 0.0 || x.is_nan() { 0.0 } else { x }
        };
        json!({
            "limit_5h": n(to_number(t.and_then(|t| t.get("limit_5h")))),
            "limit_7d": n(to_number(t.and_then(|t| t.get("limit_7d")))),
            "max_concurrency": vm2_core::routing::capacity::table(routing)[if k == "max" { "anthropic_max" } else { "anthropic_pro" }]["max_concurrency"],
            "max_rpm": n(num_or0("max_rpm")),
        })
    };
    // quotaGuardConfigOf(quota) (pool-scheduler.mjs:208)
    let ratio = |v: Js<'_>, d: f64| {
        let x = to_number(v);
        if x.is_finite() && x > 0.0 && x <= 1.0 {
            x
        } else {
            d
        }
    };
    let stop = ratio(prop(raw_quota, "exhaustion_guard_stop"), 0.95);
    let fresh = stop.min(ratio(prop(raw_quota, "exhaustion_guard_new_session"), 0.85));
    let (split_enabled, fable_share) =
        vm2_sched_helpers::panel::slots::quota::weekly_split_config(raw_quota);
    let gate_src = match daily_gate_override {
        Some(v @ Value::Object(_)) => Some(v),
        _ => crate::js::path(r, &["quota", "daily_session_gate"]),
    };
    let gate_default = json!({});
    let gate = vm2_core::routing::normalize::normalize_daily_session_gate(
        gate_src.or(Some(&gate_default)),
    );
    let large_cold = {
        let x = to_number(prop(raw_quota, "large_cold_uncached_tokens"));
        if x.is_finite() && x > 0.0 {
            x.floor()
        } else {
            100_000.0
        }
    };
    json!({
        "tiers": { "default": map_tier("default"), "pro": map_tier("pro"), "max": map_tier("max") },
        "quota": {
            "block_on_5h": not_false(prop(raw_quota, "block_on_5h")),
            "block_on_7d": not_false(prop(raw_quota, "block_on_7d")),
            "exhaustion_guard": is_true(prop(raw_quota, "exhaustion_guard")),
            "exhaustion_guard_new_session": n(fresh),
            "exhaustion_guard_stop": n(stop),
            "gate_overshoot": n(vm2_sched_helpers::panel::slots::quota::gate_overshoot_of(raw_quota)),
            "guard_large_cold": not_false(prop(raw_quota, "guard_large_cold")),
            "critical_band": n(vm2_sched_helpers::panel::slots::quota::critical_band_of(raw_quota)),
            "large_cold_uncached_tokens": n(large_cold),
            "fable_requires_max": not_false(prop(scheduler, "fable_requires_max")),
            // #4492 shipped the Fable weekly gate in the scheduler policy but nothing projected
            // it, so `fable_7d_gate` could never be turned on from routing config.
            "fable_7d_gate": is_true(prop(scheduler, "fable_7d_gate")),
            "weekly_split": { "enabled": split_enabled, "fable_share": n(fable_share) },
            "daily_session_gate": {
                "enabled": is_true(gate.get("enabled")),
                "reset_timezone": gate.get("reset_timezone").cloned().unwrap_or(s("UTC")),
                "tier_limits": gate.get("tier_limits").cloned().unwrap_or(json!({})),
                "hourly_tier_limits": gate.get("hourly_tier_limits").cloned().unwrap_or(json!({})),
            },
        },
    })
}

/// Trusted JEV downgrade pool ids (:3395-3426): enabled `downgrade` role pools first, then the
/// configured ids that name an enabled pool.
pub fn trusted_downgrade_ids(
    pools: &[Value],
    routing: &Value,
    risk_audit_policy: Option<&Value>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in pools {
        if p.get("enabled") == Some(&Value::Bool(true))
            && p.get("pool_role").and_then(Value::as_str) == Some("downgrade")
        {
            if let Some(id) = p.get("id").and_then(Value::as_str) {
                if !out.iter().any(|x| x == id) {
                    out.push(id.to_owned());
                }
            }
        }
    }
    let r = Some(routing);
    let configured = [
        crate::js::path(r, &["jev", "downgrade_pool_id"]),
        crate::js::path(r, &["intercept", "downgrade_pool_id"]),
        prop(risk_audit_policy, "downgrade_pool"),
        prop(risk_audit_policy, "downgrade_pool_id"),
    ];
    for raw in configured {
        let id = if truthy(raw) {
            js_trim(&to_js_string(raw)).to_owned()
        } else {
            String::new()
        };
        if id.is_empty() {
            continue;
        }
        // poolsById: the last pool with this id wins (Map#set).
        let enabled = pools
            .iter()
            .rev()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(id.as_str()))
            .is_some_and(|p| p.get("enabled") == Some(&Value::Bool(true)));
        if enabled && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

#[test]
fn codex_new_session_ratio_survives_panel_normalization_and_snapshot_projection() {
    use vm2_sched_helpers::panel::slots::summary::normalize_openai_quota_policy;
    for (input, expected) in [
        (json!(0.9), Some(json!(0.9))),
        (json!(0), None),
        (json!(0.1), None),
        (json!("1"), None),
    ] {
        let quota = normalize_openai_quota_policy(Some(&json!({"new_session_ratio":input})));
        let snapshot = codex_quota(&json!({"codex":{"quota":quota}}));
        assert_eq!(snapshot.get("new_session_ratio"), expected.as_ref());
    }
}

#[test]
fn codex_account_max_concurrency_is_off_by_default_and_projected_when_set() {
    // Unset (and invalid) = off: the key must not appear, so `CodexQuotaPolicy` keeps its
    // serde default of 0 and behaviour is unchanged.
    assert_eq!(
        codex_quota(&json!({"codex":{"quota":{}}})).get("account_max_concurrency"),
        None
    );
    for bad in [json!(0), json!(1025), json!(1.5), json!("3"), json!(null)] {
        assert_eq!(
            codex_quota(&json!({"codex":{"quota":{"account_max_concurrency": bad}}}))
                .get("account_max_concurrency"),
            None,
            "invalid value must stay off: {bad}"
        );
    }
    assert_eq!(
        codex_quota(&json!({"codex":{"quota":{"account_max_concurrency": 6}}}))
            .get("account_max_concurrency")
            .and_then(Value::as_u64),
        Some(6)
    );
}

#[test]
fn codex_daily_session_limit_survives_panel_normalization_and_snapshot_projection() {
    use vm2_sched_helpers::panel::slots::summary::normalize_openai_quota_policy;
    for (input, expected) in [
        (json!(20), Some(json!(20))),
        (json!(0), None),
        (json!(0.5), None),
        (json!("1"), None),
    ] {
        let quota = normalize_openai_quota_policy(Some(&json!({"daily_session_limit":input})));
        let snapshot = codex_quota(&json!({"codex":{"quota":quota}}));
        assert_eq!(snapshot.get("daily_session_limit"), expected.as_ref());
    }
}

#[test]
fn codex_daily_image_limit_survives_panel_normalization_and_snapshot_projection() {
    use vm2_sched_helpers::panel::slots::summary::{
        codex_window_override, normalize_openai_quota_policy,
    };
    for (input, expected) in [
        (json!(20), Some(json!(20))),
        (json!(0), None),
        (json!(0.5), None),
        (json!(-1), None),
        (json!("1"), None),
    ] {
        let quota = normalize_openai_quota_policy(Some(&json!({"daily_image_limit":input})));
        let snapshot = codex_quota(&json!({"codex":{"quota":quota}}));
        assert_eq!(snapshot.get("daily_image_limit"), expected.as_ref());
    }
    // Per-slot 3-way override: 0 (unlimited) and positive integer both project; invalid is dropped.
    assert_eq!(
        codex_window_override(&json!({"quota_override": {"daily_image_limit": 0}})),
        Some(json!({"daily_image_limit": 0}))
    );
    assert_eq!(
        codex_window_override(
            &json!({"policy": {"quota": {"limit_5h": 0.9, "daily_image_limit": 15}}})
        ),
        Some(json!({"limit_5h": 0.9, "daily_image_limit": 15}))
    );
    assert_eq!(
        codex_window_override(&json!({"quota_override": {"daily_image_limit": -3}})),
        None
    );
}

#[test]
fn openai_and_api_groups_inherit_idle_window_for_all_strategies() {
    let routing = json!({"unbound_idle_first_window_seconds":120});
    let cfg = VirtualCfg::from_routing(&json!({"pool":routing}));
    for scope in ["openai", "api"] {
        for strategy in ["balanced", "fill", "cache_first"] {
            for (window, expected) in [(Value::Null, 120), (json!(0), 0), (json!(42), 42)] {
                let pool = map_db_pool(
                    &json!({"id":"group", "provider_scope":scope,
                    "intra_tier_strategy":strategy,"unbound_idle_first_window_seconds":window}),
                    Some(&routing),
                    &cfg,
                );
                assert_eq!(pool["unbound_idle_first_window_seconds"], expected);
            }
        }
    }
}

#[test]
fn gemini_pools_and_virtual_gemini_default_unbound_idle_first_to_300_and_allow_override() {
    let default_vcfg = VirtualCfg::from_routing(&json!({}));
    let default_db_pool = map_db_pool(
        &json!({
            "id": "pool_gem_default",
            "provider_scope": "google",
            "enabled": true,
            "members": [],
        }),
        None,
        &default_vcfg,
    );
    assert_eq!(
        default_db_pool.get("unbound_idle_first_window_seconds"),
        Some(&json!(300))
    );

    let inherited_pool_routing = json!({ "unbound_idle_first_window_seconds": 180 });
    let inherited_vcfg = VirtualCfg::from_routing(&json!({ "pool": inherited_pool_routing }));
    let inherited_db_pool = map_db_pool(
        &json!({
            "id": "pool_gem_inherit",
            "provider_scope": "google",
            "enabled": true,
            "members": [],
        }),
        Some(&inherited_pool_routing),
        &inherited_vcfg,
    );
    assert_eq!(
        inherited_db_pool.get("unbound_idle_first_window_seconds"),
        Some(&json!(180))
    );

    let zero_pool_routing = json!({ "unbound_idle_first_window_seconds": 300 });
    let zero_vcfg = VirtualCfg::from_routing(&json!({ "pool": zero_pool_routing }));
    let explicit_zero_pool = map_db_pool(
        &json!({
            "id": "pool_gem_zero",
            "provider_scope": "google",
            "enabled": true,
            "unbound_idle_first_window_seconds": 0,
            "members": [],
        }),
        Some(&zero_pool_routing),
        &zero_vcfg,
    );
    assert_eq!(
        explicit_zero_pool.get("unbound_idle_first_window_seconds"),
        Some(&json!(0))
    );

    let default_virtual =
        VirtualCfg::from_routing(&json!({})).virtual_pools(vec![], vec![], vec![], vec![]);
    let vg = default_virtual
        .iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(VIRTUAL_GEMINI))
        .expect("__virtual_gemini__ must exist");
    assert_eq!(
        vg.get("unbound_idle_first_window_seconds"),
        Some(&json!(300))
    );

    let custom_virtual = VirtualCfg::from_routing(&json!({
        "pool": { "unbound_idle_first_window_seconds": 0 }
    }))
    .virtual_pools(vec![], vec![], vec![], vec![]);
    let vg_zero = custom_virtual
        .iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(VIRTUAL_GEMINI))
        .expect("__virtual_gemini__ must exist");
    assert_eq!(
        vg_zero.get("unbound_idle_first_window_seconds"),
        Some(&json!(0))
    );
}

#[test]
fn settings_capacity_queue_preserves_zero_and_provider_overrides() {
    for max_queue in [0, 7] {
        let routing = json!({
            "pool": {"queue_max": 23, "fallback_wait_timeout_ms": 17000, "queue_timeout_ms": 4000},
            "codex": {"pool": {"queue_timeout_ms": 0}},
            "gemini": {"pool": {"max_queue": max_queue, "queue_timeout_ms": 6000}},
            "inference": {"session_slots": 5}
        });
        let pools =
            VirtualCfg::from_routing(&routing).virtual_pools(vec![], vec![], vec![], vec![]);
        for (id, depth, wait) in [
            (VIRTUAL_GEMINI, max_queue, 6000),
            (VIRTUAL_CODEX, 23, 0),
            (VIRTUAL_API, 23, 17000),
            (VIRTUAL_CLAUDE, 23, 17000),
            (VIRTUAL_ALL, 23, 17000),
        ] {
            let raw = pools.iter().find(|p| p["id"] == id).unwrap();
            let pool: scheduler_proto::PoolConfig = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!((pool.queue_max, pool.queue_wait_ms), (depth, wait), "{id}");
            assert_eq!(pool.session_queue_max, 16);
        }
    }
}

#[test]
fn virtual_codex_session_queue_timeout_is_never_shorter_than_the_retry_deadline() {
    for (routing, expected) in [
        (json!({}), 120_000),
        (
            json!({ "failover": { "total_retry_deadline_ms": 120_000 } }),
            120_000,
        ),
        (
            json!({ "failover": { "total_retry_deadline_ms": 180_000 } }),
            180_000,
        ),
        (
            json!({ "failover": { "total_retry_deadline_ms": 45_000 } }),
            60_000,
        ),
        (
            json!({ "failover": { "total_retry_deadline_ms": 0 } }),
            120_000,
        ),
        (
            json!({ "failover": { "total_retry_deadline_ms": -1 } }),
            120_000,
        ),
        (
            json!({ "failover": { "total_retry_deadline_ms": "30000" } }),
            120_000,
        ),
        (
            json!({ "failover": { "total_retry_deadline_ms": null } }),
            120_000,
        ),
        (json!({ "failover": null }), 120_000),
        (
            json!({ "failover": { "total_retry_deadline_ms": 119_999.6 } }),
            120_000,
        ),
        (
            json!({ "failover": { "total_retry_deadline_ms": 600_000 } }),
            300_000,
        ),
    ] {
        let pools =
            VirtualCfg::from_routing(&routing).virtual_pools(vec![], vec![], vec![], vec![]);
        let codex = pools
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(VIRTUAL_CODEX))
            .expect("__virtual_codex__ must exist");
        assert_eq!(
            codex
                .get("session_queue_timeout_ms")
                .and_then(Value::as_u64),
            Some(expected),
            "routing {routing}"
        );
        let decoded: scheduler_proto::PoolConfig =
            serde_json::from_value(codex.clone()).expect("virtual codex pool must decode");
        assert_eq!(
            decoded.session_queue_timeout_ms, expected,
            "routing {routing}"
        );
        for other in [VIRTUAL_CLAUDE, VIRTUAL_GEMINI, VIRTUAL_API, VIRTUAL_ALL] {
            let pool = pools
                .iter()
                .find(|p| p.get("id").and_then(Value::as_str) == Some(other))
                .expect("virtual pool must exist");
            assert_eq!(
                pool.get("session_queue_timeout_ms").and_then(Value::as_u64),
                Some(60_000),
                "{other} must keep the 60s default (routing {routing})"
            );
        }
    }
}

#[test]
fn fable_7d_gate_is_off_by_default_and_projected_when_set() {
    // #4492 shipped the gate in the scheduler policy; the projection has to carry it or the
    // routing switch can never turn it on. Unset or non-boolean stays off.
    let off = anthropic_quota_policy(&json!({}), None);
    assert_eq!(off.pointer("/quota/fable_7d_gate"), Some(&json!(false)));
    let on = anthropic_quota_policy(&json!({"pool": {"fable_7d_gate": true}}), None);
    assert_eq!(on.pointer("/quota/fable_7d_gate"), Some(&json!(true)));
    for bad in [json!("true"), json!(1), json!(null)] {
        let projected = anthropic_quota_policy(&json!({"pool": {"fable_7d_gate": bad}}), None);
        assert_eq!(
            projected.pointer("/quota/fable_7d_gate"),
            Some(&json!(false)),
            "non-boolean value must stay off: {bad}"
        );
    }
}

#[test]
fn db_pools_and_virtual_pools_resolve_global_and_provider_strategy_inheritance() {
    // Global = cache_first, Codex = fill override, Gemini = null (inherits global).
    let routing = json!({
        "pool": { "strategy": "cache_first" },
        "codex": { "pool": { "strategy": "fill" } },
        "gemini": { "pool": { "strategy": null } },
    });
    let vcfg = VirtualCfg::from_routing(&routing);
    let vps = vcfg.virtual_pools(vec![], vec![], vec![], vec![]);
    let strat_of = |pools: &[Value], id: &str| -> String {
        pools
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
            .and_then(|p| p.get("intra_tier_strategy"))
            .and_then(Value::as_str)
            .unwrap()
            .to_owned()
    };
    assert_eq!(strat_of(&vps, VIRTUAL_CLAUDE), "cache_first");
    assert_eq!(strat_of(&vps, VIRTUAL_CODEX), "fill");
    assert_eq!(strat_of(&vps, VIRTUAL_GEMINI), "cache_first");
    assert_eq!(strat_of(&vps, VIRTUAL_API), "cache_first");
    assert_eq!(strat_of(&vps, VIRTUAL_ALL), "cache_first");

    // DB pools with "inherit", null, or "" resolve by provider_scope.
    for (scope, expected) in [
        ("anthropic", "cache_first"),
        ("openai", "fill"),
        ("google", "cache_first"),
        ("api", "cache_first"),
        ("mixed", "cache_first"),
    ] {
        for raw_strat in [json!("inherit"), json!("INHERIT"), json!(null), json!("")] {
            let mapped = map_db_pool(
                &json!({
                    "id": format!("pool_{scope}"),
                    "provider_scope": scope,
                    "intra_tier_strategy": raw_strat,
                    "members": [],
                }),
                routing.get("pool"),
                &vcfg,
            );
            assert_eq!(
                mapped.get("intra_tier_strategy").and_then(Value::as_str),
                Some(expected),
                "scope={scope} raw_strat={raw_strat}"
            );
        }
    }

    // Explicit DB pool strategies stay unchanged regardless of global/provider overrides.
    for (raw, expected) in [
        ("balanced", "balanced"),
        ("least_inflight_swrr", "balanced"),
        ("fill", "fill"),
        ("cache_first", "cache_first"),
        ("ordered", "ordered"),
    ] {
        let mapped = map_db_pool(
            &json!({
                "id": "pool_explicit",
                "provider_scope": "anthropic",
                "intra_tier_strategy": raw,
                "members": [],
            }),
            routing.get("pool"),
            &vcfg,
        );
        assert_eq!(
            mapped.get("intra_tier_strategy").and_then(Value::as_str),
            Some(expected),
            "explicit raw={raw}"
        );
    }

    // Explicit gemini override + codex null fallback back to global fill.
    let routing_gem_override = json!({
        "pool": { "strategy": "fill" },
        "codex": { "pool": { "strategy": null } },
        "gemini": { "pool": { "strategy": "cache_first" } },
    });
    let vcfg2 = VirtualCfg::from_routing(&routing_gem_override);
    let mapped_oai = map_db_pool(
        &json!({ "id": "p_oai", "provider_scope": "openai", "intra_tier_strategy": "inherit", "members": [] }),
        routing_gem_override.get("pool"),
        &vcfg2,
    );
    let mapped_gem = map_db_pool(
        &json!({ "id": "p_gem", "provider_scope": "google", "intra_tier_strategy": "inherit", "members": [] }),
        routing_gem_override.get("pool"),
        &vcfg2,
    );
    assert_eq!(mapped_oai["intra_tier_strategy"], json!("fill"));
    assert_eq!(mapped_gem["intra_tier_strategy"], json!("cache_first"));
}

#[test]
fn db_pools_of_one_vendor_follow_its_switch_when_slow_settings() {
    let escape = |enabled: bool, ttft: u64, rate: f64, cooldown: u64| {
        json!({
            "sticky_escape_enabled": enabled,
            "sticky_escape_ttft_ms": ttft,
            "sticky_escape_error_rate": rate,
            "sticky_escape_cooldown_ms": cooldown,
        })
    };
    let wanted = [
        ("anthropic", escape(false, 1_000, 0.1, 10_000)),
        ("openai", escape(true, 2_000, 0.2, 20_000)),
        ("google", escape(true, 3_000, 0.3, 30_000)),
    ];
    let mut routing = json!({"vendors": {}});
    for (vendor, session) in &wanted {
        let mut policy = vm2_core::routing::vendors::legacy_policy(&json!({}), vendor);
        for (key, value) in session.as_object().unwrap() {
            policy["session"][key] = value.clone();
        }
        routing["vendors"][vendor] = policy;
    }
    let vcfg = VirtualCfg::from_routing(&routing);
    let map = |scope: &str| {
        let row = json!({"id": "p", "provider_scope": scope, "members": []});
        map_db_pool(&row, None, &vcfg)
    };
    for (vendor, session) in &wanted {
        let mapped = map(vendor);
        for (key, value) in session.as_object().unwrap() {
            assert_eq!(&mapped[key], value, "{vendor} {key}");
        }
    }
    // Mixed pools keep their own policy: no vendor's settings, so the scheduler's defaults.
    for scope in ["mixed", "api"] {
        let mapped = map(scope);
        for key in wanted[0].1.as_object().unwrap().keys() {
            assert_eq!(mapped.get(key), None, "{scope} {key}");
        }
    }
}
