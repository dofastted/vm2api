//! Model policy lookups the body transforms need (model-policy.mjs:582-854, context-1m.mjs).
//!
//! Node keeps the normalised policy document (`settings.model_policy`, seeded by `seedDefaultPolicy`)
//! in a module global. Here the document is a snapshot handed in by the data layer; lookups follow
//! `resolvePolicyModelId` / `getModelEntry` / `heuristicCapabilities` exactly.

use serde_json::{Value, json};
use vm2_core::jscompat_local::json::num as js_num;
use vm2_core::jscompat_local::string::{js_lower as lower, js_trim};
use vm2_core::jscompat_local::value::{to_js_string, to_number, truthy};

fn to_number_opt(v: Option<&Value>) -> f64 {
    to_number(v)
}

fn str_or_empty_falsy(v: Option<&Value>) -> String {
    match v {
        Some(v) if truthy(Some(v)) => to_js_string(Some(v)),
        _ => String::new(),
    }
}

pub const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
pub const CLAUDE_CODE_1M_SUFFIX: &str = "[1m]";
pub const FALLBACK_MAX_TOKENS: f64 = 4096.0;

/// context-1m.mjs `stripClaudeCode1mSuffix`.
pub fn strip_claude_code_1m_suffix(model: &str) -> &str {
    let mut out = model;
    while out.len() > CLAUDE_CODE_1M_SUFFIX.len()
        && out.is_char_boundary(out.len() - CLAUDE_CODE_1M_SUFFIX.len())
        && out[out.len() - CLAUDE_CODE_1M_SUFFIX.len()..]
            .eq_ignore_ascii_case(CLAUDE_CODE_1M_SUFFIX)
    {
        out = &out[..out.len() - CLAUDE_CODE_1M_SUFFIX.len()];
    }
    out
}

/// context-1m.mjs `hasClaudeCode1mSuffix`.
pub fn has_claude_code_1m_suffix(model: &str) -> bool {
    strip_claude_code_1m_suffix(model).len() != model.len()
}

/// The normalised model policy document.
#[derive(Debug, Clone)]
pub struct ModelPolicy {
    doc: Value,
}

impl Default for ModelPolicy {
    fn default() -> Self {
        Self {
            doc: json!({ "defaults": {}, "models": {}, "aliases": {} }),
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn cap(
    context_window: u64,
    supports_1m: bool,
    thinking_mode: &str,
    supports_adaptive: bool,
    requires_adaptive: bool,
    supports_interleaved: bool,
    supports_effort: bool,
    supports_context_management: bool,
) -> Value {
    json!({
        "context_window": context_window,
        "supports_1m": supports_1m,
        "thinking_mode": thinking_mode,
        "supports_adaptive": supports_adaptive,
        "requires_adaptive": requires_adaptive,
        "supports_interleaved": supports_interleaved,
        "supports_effort": supports_effort,
        "supports_context_management": supports_context_management,
    })
}

/// model-policy.mjs:593 `heuristicCapabilities`.
pub fn heuristic_capabilities(model_id: &str) -> Value {
    let m = lower(model_id);
    let starts = |p: &str| m.starts_with(p);
    if starts("gpt-") || starts("codex-") {
        return cap(
            272_000,
            false,
            "enabled_only",
            false,
            false,
            false,
            true,
            false,
        );
    }
    if m.contains("claude-haiku-5") {
        return cap(
            100_000,
            false,
            "adaptive_or_enabled",
            true,
            false,
            true,
            true,
            true,
        );
    }
    if m.contains("haiku") || m.contains("claude-3.") || m.contains("claude-3-") {
        return cap(
            200_000,
            false,
            "enabled_only",
            false,
            false,
            false,
            false,
            false,
        );
    }
    if m.contains("claude-sonnet-4-5") || m.contains("claude-opus-4-5") {
        return sonnet45();
    }
    if adaptive_only_opus_sonnet(&m)
        || m.contains("claude-fable-5")
        || m.contains("claude-mythos-5")
    {
        return cap(
            1_000_000,
            true,
            "adaptive_only",
            true,
            true,
            true,
            true,
            true,
        );
    }
    if m.contains("claude-opus-5")
        || m.contains("claude-sonnet-5")
        || m.contains("claude-opus-4-7")
        || m.contains("claude-opus-4-8")
    {
        return cap(
            1_000_000,
            true,
            "adaptive_or_enabled",
            true,
            false,
            true,
            true,
            true,
        );
    }
    cap(
        1_000_000,
        true,
        "adaptive_or_enabled",
        true,
        false,
        true,
        true,
        true,
    )
}

fn sonnet45() -> Value {
    // CAP_SONNET45 (model-policy.mjs:74).
    cap(
        200_000,
        false,
        "enabled_only",
        false,
        false,
        true,
        false,
        true,
    )
}

/// `/claude-(?:opus|sonnet)-5[-.][56](?![0-9])/`.
fn adaptive_only_opus_sonnet(m: &str) -> bool {
    for fam in ["claude-opus-5", "claude-sonnet-5"] {
        let mut from = 0;
        while let Some(pos) = m[from..].find(fam) {
            let rest = &m[from + pos + fam.len()..];
            for suf in ["-5", ".5", "-6", ".6"] {
                if let Some(after) = rest.strip_prefix(suf) {
                    if !after.starts_with(|c: char| c.is_ascii_digit()) {
                        return true;
                    }
                }
            }
            from += pos + 1;
        }
    }
    false
}

/// model-policy.mjs:155 `seedDefaultPolicy()` as Node returns it on a store without a
/// `settings.model_policy` row (the D2 golden `d2-model-policy` `seed` case; `updated_at` is the
/// wall clock there and is set by [`ModelPolicy::seed_default`]).
const SEED_DOC: &str = include_str!("model_policy_seed.json");

impl ModelPolicy {
    pub fn new(doc: Value) -> Self {
        Self { doc }
    }

    /// model-policy.mjs:609 `loadModelPolicy` without a stored row: `seedDefaultPolicy()`
    /// (`updated_at` = `now_iso`).
    pub fn seed_default(now_iso: &str) -> Self {
        let mut doc: Value = serde_json::from_str(SEED_DOC).unwrap_or(Value::Null);
        if let Some(o) = doc.as_object_mut() {
            o.insert("updated_at".into(), Value::String(now_iso.to_owned()));
        }
        Self { doc }
    }

    pub fn doc(&self) -> &Value {
        &self.doc
    }

    fn models(&self) -> Option<&serde_json::Map<String, Value>> {
        self.doc.get("models").and_then(Value::as_object)
    }

    /// model-policy.mjs:725 `resolvePolicyModelId`.
    pub fn resolve_id(&self, raw: &str) -> Option<String> {
        let m = js_trim(raw);
        if m.is_empty() {
            return None;
        }
        let bare = m.split('/').rfind(|s| !s.is_empty()).unwrap_or(m);
        let lowered = lower(strip_claude_code_1m_suffix(bare));
        let models = self.models();
        let has = |id: &str| models.is_some_and(|ms| ms.contains_key(id));
        let aliases = self.doc.get("aliases").and_then(Value::as_object);
        let alias_target = aliases
            .and_then(|a| {
                a.get(&lowered)
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| a.get(bare))
            })
            .and_then(Value::as_str);
        if let Some(t) = alias_target {
            if has(t) {
                return Some(t.to_owned());
            }
        }
        if has(bare) {
            return Some(bare.to_owned());
        }
        if has(&lowered) {
            return Some(lowered);
        }
        if let Some(ms) = models {
            for (id, cfg) in ms {
                if let Some(list) = cfg.get("aliases").and_then(Value::as_array) {
                    if list
                        .iter()
                        .any(|a| lower(&to_js_string(Some(a))) == lowered)
                    {
                        return Some(id.clone());
                    }
                }
            }
            for id in ms.keys() {
                if lower(id) == lowered {
                    return Some(id.clone());
                }
            }
        }
        Some(bare.to_owned())
    }

    /// model-policy.mjs:749 `getModelEntry`.
    pub fn entry(&self, model_id: &str) -> Value {
        let key = self.resolve_id(model_id);
        if let Some(k) = &key {
            if let Some(cfg) = self.models().and_then(|m| m.get(k)) {
                let mut out = serde_json::Map::new();
                out.insert("id".into(), Value::String(k.clone()));
                if let Some(o) = cfg.as_object() {
                    for (kk, vv) in o {
                        out.insert(kk.clone(), vv.clone());
                    }
                }
                return Value::Object(out);
            }
        }
        let id = key.unwrap_or_else(|| model_id.to_owned());
        let caps = heuristic_capabilities(&id);
        let defaults = self.doc.get("defaults").cloned().unwrap_or(Value::Null);
        let d = |k: &str| defaults.get(k).cloned();
        let truthy_or = |k: &str, dflt: f64| -> Value {
            match d(k) {
                Some(v) if truthy(Some(&v)) => v,
                _ => js_num(dflt),
            }
        };
        let strip = !matches!(d("strip_context_1m"), Some(Value::Bool(false)));
        let enabled = !matches!(d("enabled"), Some(Value::Bool(false)));
        let supports_adaptive = caps.get("supports_adaptive") == Some(&Value::Bool(true));
        json!({
            "id": id,
            "enabled": enabled,
            "display_name": id,
            "family": "other",
            "sort": 999,
            "capabilities": caps,
            "betas": {
                "required": ["oauth-2025-04-20", "interleaved-thinking-2025-05-14"],
                "drop": if strip { json!([CONTEXT_1M_BETA]) } else { json!([]) },
                "allow_client": true,
            },
            "params": {
                "max_tokens_default": truthy_or("max_tokens", 16384.0),
                "max_tokens_cap": 64000,
                "thinking_fallback_budget": truthy_or("thinking_fallback_budget", 4096.0),
                "on_adaptive": if supports_adaptive { "passthrough" } else { "convert_to_enabled" },
                "on_enabled": "passthrough",
            },
            "aliases": [],
            "_heuristic": true,
        })
    }

    pub fn capabilities(&self, model_id: &str) -> Value {
        self.entry(model_id)
            .get("capabilities")
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub fn params(&self, model_id: &str) -> Value {
        self.entry(model_id)
            .get("params")
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// model-policy.mjs:1204 `defaultMaxTokensForModel`.
    pub fn default_max_tokens(&self, model_id: &str) -> f64 {
        let params = self.params(model_id);
        let num = |k: &str| to_number_opt(params.get(k));
        let n = num("max_tokens_default");
        let cap = num("max_tokens_cap");
        let mut out = if n.is_finite() && n > 0.0 {
            n
        } else {
            FALLBACK_MAX_TOKENS
        };
        if cap.is_finite() && cap > 0.0 && out > cap {
            out = cap;
        }
        out
    }

    /// model-policy.mjs:791 `modelDirectiveForCrag`.
    pub fn model_directive_for_crag(&self, model_id: &str) -> Value {
        let entry = self.entry(model_id);
        let empty = Value::Object(Default::default());
        let caps = entry
            .get("capabilities")
            .filter(|v| truthy(Some(v)))
            .unwrap_or(&empty);
        let params = entry
            .get("params")
            .filter(|v| truthy(Some(v)))
            .unwrap_or(&empty);
        let positive = |v: Option<&Value>| -> f64 {
            let n = to_number_opt(v);
            if vm2_core::jscompat_local::number::is_safe_integer(n) && n > 0.0 {
                n
            } else {
                0.0
            }
        };
        let s = |v: Option<&Value>| str_or_empty_falsy(v);
        let t = |v: Option<&Value>| v == Some(&Value::Bool(true));
        let drop: Vec<Value> = entry
            .get("betas")
            .and_then(|b| b.get("drop"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|b| str_or_empty_falsy(Some(b)))
                    .filter(|s| !s.is_empty())
                    .map(Value::String)
                    .collect()
            })
            .unwrap_or_default();
        let mut p = serde_json::Map::new();
        p.insert(
            "max_tokens_default".into(),
            js_num(positive(params.get("max_tokens_default"))),
        );
        p.insert(
            "max_tokens_cap".into(),
            js_num(positive(params.get("max_tokens_cap"))),
        );
        p.insert(
            "thinking_fallback_budget".into(),
            js_num(positive(params.get("thinking_fallback_budget"))),
        );
        p.insert(
            "on_adaptive".into(),
            Value::String(s(params.get("on_adaptive"))),
        );
        p.insert(
            "on_enabled".into(),
            Value::String(s(params.get("on_enabled"))),
        );
        if params
            .get("default_effort")
            .is_some_and(|v| truthy(Some(v)))
        {
            p.insert(
                "default_effort".into(),
                Value::String(to_js_string(Some(&params["default_effort"]))),
            );
        }
        let id = entry
            .get("id")
            .filter(|v| truthy(Some(v)))
            .map(|v| to_js_string(Some(v)))
            .unwrap_or_else(|| model_id.to_owned());
        json!({
            "id": id,
            "capabilities": {
                "thinking_mode": s(caps.get("thinking_mode")),
                "supports_adaptive": t(caps.get("supports_adaptive")),
                "requires_adaptive": t(caps.get("requires_adaptive")),
                "supports_effort": t(caps.get("supports_effort")),
                "supports_context_management": t(caps.get("supports_context_management")),
                "supports_1m": t(caps.get("supports_1m")),
                "supports_interleaved": t(caps.get("supports_interleaved")),
            },
            "params": Value::Object(p),
            "betas": { "drop": drop },
        })
    }
}

/// context-1m.mjs `matchContext1mPattern(pattern, model)`.
pub fn match_context_1m_pattern(pattern: &str, model: &str) -> bool {
    let p = lower(js_trim(pattern));
    if p.is_empty() {
        return false;
    }
    let raw = js_trim(model);
    if raw.is_empty() {
        return false;
    }
    let last = raw.split('/').rfind(|s| !s.is_empty()).unwrap_or(raw);
    let bare = lower(strip_claude_code_1m_suffix(last));
    match p.strip_suffix('*') {
        Some(prefix) => bare.starts_with(prefix),
        None => bare == p,
    }
}

impl ModelPolicy {
    /// `getContext1mWhitelist()` (`normalizeContext1mWhitelist(defaults.context_1m_whitelist, DEFAULT)`).
    pub fn context_1m_whitelist(&self) -> Vec<String> {
        match self
            .doc
            .get("defaults")
            .and_then(|d| d.get("context_1m_whitelist"))
            .and_then(Value::as_array)
        {
            Some(a) => {
                let mut out: Vec<String> = Vec::new();
                for v in a {
                    let s = js_trim(&str_or_empty_falsy(Some(v))).to_owned();
                    if !s.is_empty() && !out.contains(&s) {
                        out.push(s);
                    }
                }
                out
            }
            None => vec!["claude-sonnet-5".into(), "claude-sonnet-5-*".into()],
        }
    }

    /// `shouldPassContext1mByPolicy(modelId)`.
    pub fn should_pass_context_1m(&self, model: &str) -> bool {
        let strip = self
            .doc
            .get("defaults")
            .and_then(|d| d.get("strip_context_1m"))
            != Some(&Value::Bool(false));
        if !strip {
            return true;
        }
        let entry = self.entry(model);
        if let Some(b) = entry
            .get("betas")
            .and_then(|b| b.get("pass_context_1m"))
            .and_then(Value::as_bool)
        {
            return b;
        }
        self.context_1m_whitelist()
            .iter()
            .any(|p| match_context_1m_pattern(p, model))
    }
}
