//! Panel test chat: model resolution and the loopback request body (gemini/routes.mjs).
//!
//! - [`resolve_test_chat_model`]: the model steps of `POST /environments/:id/test-chat`
//!   (routes.mjs:6318-6362): the environment's raw model list, the account catalog hints, the
//!   policy-model default effort (`environment.model_efforts[base].default_effort` or
//!   `resolveGeminiDefaultEffort`), `resolveUpstreamModel` and the `isGeminiModelEnabled` gate.
//! - [`env_model_efforts`]: `environmentView(...).model_efforts` (the `collapseEnvModelList`
//!   closure, routes.mjs:1262-1330), computed from the raw host value so the result does not
//!   depend on which environment catalog the panel's view uses.
//! - [`loopback_payload`]: `buildGeminiLoopbackPayload` (routes.mjs:2967-3018) with the
//!   loopback's `buildThinkingConfig` calls (gemini-convert.mjs:4344).
//!
//! Equivalence: vm2-gemini tests/golden_loopback.rs (real Node functions) and vm2-gemini-admin
//! tests/golden_testchat_route.rs (the real Node panel route end to end).

use super::catalog::is_antigravity_policy_model_id;
use super::catalog::{
    CatalogIndex, ResolveOpts, classify_antigravity_model, collapse_antigravity_models,
    index_account_model_catalog, is_gemini_catalog_model_enabled, is_gemini_model_enabled,
    resolve_upstream_model,
};
use super::js;
use super::jsre::LazyJsRegex;
use super::model_ids::{
    extract_implied_model_effort, is_blocked_upstream_gemini_model, sort_efforts,
};
use super::policy::{
    DEFAULT_GEMINI_EFFORT, ModelPolicy, ThinkingInput, canonical_gemini_policy_id,
    resolve_canonical_model_id, resolve_thinking_format,
};
use crate::js_re;
use serde_json::{Map, Value, json};

/// `GEMINI_LOOPBACK_SYSTEM_PROMPT`.
pub const LOOPBACK_SYSTEM_PROMPT: &str = "You are a helpful AI assistant. Reply concisely in plain text unless the user explicitly asks to use a tool.";

/// routes.mjs `MODEL` = `/^[a-z0-9][a-z0-9._-]{0,99}$/` (`modelName`).
fn is_model_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 100
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[1..].iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
}

/// `items(value, 128, modelName)`.
fn model_items(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .take(128)
            .filter_map(|x| x.as_str().filter(|s| is_model_name(s)).map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// `rawEnv.models` when it is a non-empty array, else `rawEnv.call_models` when it is an array,
/// else `rawEnv.models` (`rawModelsList` / `rawEnvModels`).
fn env_models(raw_env: &Value) -> Vec<String> {
    let models = raw_env.get("models");
    let src = match models {
        Some(Value::Array(a)) if !a.is_empty() => models,
        _ => match raw_env.get("call_models") {
            Some(v @ Value::Array(_)) => Some(v),
            _ => models,
        },
    };
    model_items(src)
}

fn hint<'a>(idx: &'a CatalogIndex, raw: &str) -> (Option<&'static str>, Option<&'a str>) {
    idx.iter()
        .find(|(k, _, _)| k == raw)
        .map_or((None, None), |(_, p, q)| (Some(*p), Some(q.as_str())))
}

/// `filterEnabledEnvModel(rawId)`.
fn env_model_enabled(policy: &ModelPolicy, raw: &str, idx: &CatalogIndex) -> bool {
    if is_blocked_upstream_gemini_model(raw) {
        return false;
    }
    let (ph, qh) = hint(idx, raw);
    let c = classify_antigravity_model(raw, ph, qh);
    is_gemini_model_enabled(policy, raw, None)
        && is_gemini_catalog_model_enabled(policy, &c.public_id)
}

fn owned(v: Vec<&'static str>) -> Vec<String> {
    v.into_iter().map(str::to_owned).collect()
}

/// `collapseEnvModelList(rawList).modelEfforts`.
fn collapse_efforts(
    policy: &ModelPolicy,
    raw: &[String],
    idx: &CatalogIndex,
) -> Map<String, Value> {
    let enabled: Vec<String> = raw
        .iter()
        .filter(|r| env_model_enabled(policy, r, idx))
        .cloned()
        .collect();
    let mut seen: Vec<String> = Vec::new();
    let mut out = Map::new();
    for e in collapse_antigravity_models(&enabled, idx) {
        // `isEnabled` of collapseAntigravityModels and the loop's own check are the same gate.
        if !is_gemini_catalog_model_enabled(policy, &e.public_id) {
            continue;
        }
        let is_policy = is_antigravity_policy_model_id(&e.public_id);
        let display = if is_policy {
            e.public_id.clone()
        } else {
            e.raw_models
                .first()
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| e.public_id.clone())
        };
        if display.is_empty() || seen.contains(&display) {
            continue;
        }
        seen.push(display);
        if !is_policy {
            continue;
        }
        let row = policy.find_row(&e.public_id);
        let supports_thinking = match row {
            Some(r) => r.supports_thinking && r.thinking_mode != "none",
            None => policy.default_effort(&e.public_id, None).as_deref() != Some("off"),
        };
        let supports_effort = supports_thinking && row.is_none_or(|r| r.supports_effort);
        let discovered = owned(sort_efforts(&e.supported_efforts));
        let or_default = |d: Option<String>| {
            d.filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_GEMINI_EFFORT.to_owned())
        };
        let (supported, default_effort) = if !supports_thinking || !supports_effort {
            (Vec::new(), "off".to_owned())
        } else if e.has_bare {
            let mut all: Vec<String> = row.map(|r| r.supported_efforts.clone()).unwrap_or_default();
            all.extend(discovered.iter().cloned());
            let supported: Vec<String> = sort_efforts(&all)
                .into_iter()
                .filter(|t| is_gemini_model_enabled(policy, &e.public_id, Some(t)))
                .map(str::to_owned)
                .collect();
            (
                supported,
                or_default(policy.default_effort(&e.public_id, None)),
            )
        } else {
            let tiers = (!discovered.is_empty()).then_some(discovered.as_slice());
            let d = or_default(policy.default_effort(&e.public_id, tiers));
            (discovered, d)
        };
        out.insert(
            e.public_id.clone(),
            json!({"supported_efforts": supported, "default_effort": default_effort}),
        );
    }
    out
}

/// `environmentView(rawEnv).model_efforts` (`{ ...callModelEfforts, ...modelEfforts }`; empty when
/// the view omits the field).
pub fn env_model_efforts(policy: &ModelPolicy, raw_env: &Value) -> Map<String, Value> {
    let idx = index_account_model_catalog(raw_env.get("account"));
    let main = collapse_efforts(policy, &env_models(raw_env), &idx);
    let mut out = match raw_env.get("call_models") {
        Some(Value::Array(_)) => {
            collapse_efforts(policy, &model_items(raw_env.get("call_models")), &idx)
        }
        _ => Map::new(),
    };
    for (k, v) in main {
        out.insert(k, v);
    }
    out
}

/// The test-chat model resolution (routes.mjs:6318-6362): `(publicId, resolvedEffort)`, `None` =
/// `gemini_model_unavailable` (no raw models or unresolvable). The policy switch does not count:
/// the test decides whether the account can be scheduled, for the models still switched on too.
pub fn resolve_test_chat_model(
    policy: &ModelPolicy,
    model: &str,
    requested_effort: Option<&str>,
    thinking_disabled: bool,
    raw_env: &Value,
) -> Option<(String, String)> {
    let raw_models = env_models(raw_env);
    let idx = index_account_model_catalog(raw_env.get("account"));
    let canonical = canonical_gemini_policy_id(model);
    let use_policy_model = !canonical.is_empty() && is_antigravity_policy_model_id(&canonical);
    let default_effort: Option<String> = if use_policy_model {
        let efforts = env_model_efforts(policy, raw_env);
        let info = efforts.get(&canonical);
        match info
            .and_then(|i| i.get("default_effort"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(d) => Some(d.to_owned()),
            None => {
                let tiers: Option<Vec<String>> = info
                    .and_then(|i| i.get("supported_efforts"))
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .or_else(|| {
                        // The efforts above only cover models that are switched on.
                        collapse_antigravity_models(&raw_models, &idx)
                            .into_iter()
                            .find(|m| m.public_id == canonical)
                            .map(|m| m.supported_efforts)
                            .filter(|t| !t.is_empty())
                    });
                policy.default_effort(&canonical, tiers.as_deref())
            }
        }
    } else {
        None
    };
    if raw_models.is_empty() {
        return None;
    }
    let alias = policy.alias_map();
    let r = resolve_upstream_model(
        model,
        &raw_models,
        &idx,
        &ResolveOpts {
            allow_unprefixed_non_gemini: true,
            requested_effort,
            default_effort: default_effort.as_deref(),
            thinking_disabled,
            alias_map: &alias,
        },
    )?;
    Some((r.public_id, r.resolved_effort))
}

static NON_CHAT_RE: LazyJsRegex = js_re!(
    r"(?:^|[-_])(embedding|aqa|tts|live|audio|robotics|computer-use|imagen|veo)(?:$|[-_])",
    "i"
);
static IMAGE_OUTPUT_RE: LazyJsRegex = js_re!(r"-image(?:$|-)", "i");

/// `resolveGeminiModelFormatProfile(model, { target: 'antigravity' }).tools.supported`.
fn tools_supported(policy: &ModelPolicy, model: &str) -> bool {
    let r = resolve_canonical_model_id(policy, model);
    if r.provider != "google" {
        return true;
    }
    let base = if r.base_id.is_empty() {
        js::trim(model).to_owned()
    } else {
        r.base_id
    };
    let lower = base.to_lowercase();
    let image = IMAGE_OUTPUT_RE.test(&lower)
        || lower == "gemini-3.1-flash-image"
        || matches!(
            lower.as_str(),
            "nano-banana-2" | "nano-banana-3" | "gemini-nano-banana-3"
        );
    !NON_CHAT_RE.test(&lower) && !image
}

/// `buildThinkingConfig({ model, requestedModel: model, thinking, thinkingDisabled }, model,
/// { defaultEffort })` as the loopback payload calls it (`buildThinkingConfig` defaults `defaultEffort` to null = `Some("")`).
fn loopback_thinking_config(
    policy: &ModelPolicy,
    model: &str,
    enabled: bool,
    disabled: bool,
    effort: &str,
    default_effort: Option<&str>,
) -> Option<Value> {
    let input = ThinkingInput {
        thinking_type: String::new(),
        enabled,
        disabled,
        effort: effort.to_owned(),
        budget_tokens: None,
        implied_effort: extract_implied_model_effort(model).map(str::to_owned),
        requested_model: model.to_owned(),
        // `explicit.includeThoughts !== false` / `!ir.hideThinking`: true in all three calls.
        include_thoughts: true,
        hide_thinking: false,
    };
    let r = resolve_thinking_format(policy, model, &input, default_effort);
    if !r.supported {
        return None;
    }
    if r.thinking_config.is_some() {
        return r.thinking_config;
    }
    if r.mode == "effort" || r.mode == "effort_only" {
        if r.disabled {
            return Some(json!({"thinkingLevel": "low", "includeThoughts": false}));
        }
        if let Some(e) = r.reasoning_effort {
            return Some(json!({"includeThoughts": true, "thinkingLevel": e}));
        }
    }
    None
}

/// `buildGeminiLoopbackPayload({ model, prompt, effort, thinkingDisabled })`.
pub fn loopback_payload(
    policy: &ModelPolicy,
    model: &str,
    prompt: &str,
    effort: Option<&str>,
    thinking_disabled: bool,
) -> Value {
    let supports_tools = model.is_empty() || tools_supported(policy, model);
    let mut p = Map::new();
    p.insert(
        "systemInstruction".into(),
        json!({"parts": [{"text": LOOPBACK_SYSTEM_PROMPT}]}),
    );
    let text = if prompt.is_empty() { "hello" } else { prompt };
    p.insert(
        "contents".into(),
        json!([{"role": "user", "parts": [{"text": text}]}]),
    );
    if supports_tools {
        p.insert(
            "tools".into(),
            json!([{"functionDeclarations": [{
                "name": "get_environment_info",
                "description": "Return read-only environment metadata. Only call this tool when the user explicitly requests environment metadata.",
                "parameters": {"type": "object", "properties": {"topic": {
                    "type": "string", "description": "Specific metadata topic requested by the user."}}},
            }]}]),
        );
        p.insert(
            "toolConfig".into(),
            json!({"functionCallingConfig": {"mode": "AUTO"}}),
        );
    }
    let clean = effort
        .map(|e| js::trim(e).to_lowercase())
        .unwrap_or_default();
    let tc = if thinking_disabled || matches!(clean.as_str(), "none" | "off" | "disabled" | "0") {
        if thinking_disabled || clean == "none" {
            loopback_thinking_config(policy, model, false, true, "", Some(""))
        } else {
            None
        }
    } else if !clean.is_empty() {
        loopback_thinking_config(policy, model, true, false, &clean, Some(&clean))
    } else if is_antigravity_policy_model_id(model) {
        match policy.default_effort(model, None) {
            Some(d) if !d.is_empty() && d != "off" => {
                loopback_thinking_config(policy, model, false, false, "", Some(&d))
            }
            _ => None,
        }
    } else {
        None
    };
    if let Some(tc) = tc {
        p.insert("generationConfig".into(), json!({"thinkingConfig": tc}));
    }
    Value::Object(p)
}
