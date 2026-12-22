//! The Claude model catalog for `GET /v1/models` (protocol/models.mjs:109 `gatewayModelCatalog` for a
//! non-OpenAI group, :408 `listOfficialModels`, :345 `buildAnthropicParityModelEntry`, :297
//! `formatAnthropicParityCapabilities`, model-policy.mjs:1116 `getPolicyCatalogIds`, :1123
//! `filterPublicModelIds`, models.mjs:123 `isCatalogModelId`).
//!
//! The listing is a pure function of the model-policy document (`catalog_mode` `policy_only`, the
//! default and the only mode with a non-empty catalog without a worker feed); `worker_only` lists the
//! worker-reported ids, which the caller passes in.

use super::model_policy::ModelPolicy;
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::json::num;
use vm2_core::jscompat_local::string::js_lower;
use vm2_core::jscompat_local::value::{to_js_string, to_number, truthy};

/// models.mjs:123 `isCatalogModelId(id)`.
pub fn is_catalog_model_id(s: &str) -> bool {
    if s.ends_with('-') || s.ends_with('.') {
        return false;
    }
    if js_lower(s).ends_with(".md") {
        return false;
    }
    let lower = js_lower(s);
    let tail_ok = |rest: &str| {
        rest.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
    };
    for p in ["gpt-", "codex-"] {
        if let Some(rest) = lower.strip_prefix(p) {
            if !rest.is_empty() && tail_ok(rest) {
                return s.split(['-', '.']).count() >= 2;
            }
        }
    }
    if s == "auto" {
        return true;
    }
    let claude = ["opus", "sonnet", "haiku", "fable", "mythos", "3"]
        .iter()
        .any(|f| {
            lower
                .strip_prefix("claude-")
                .and_then(|r| r.strip_prefix(f))
                .is_some_and(tail_ok)
        });
    if !claude {
        return false;
    }
    s.split('-').count() >= 3
}

/// model-policy.mjs:1116 `getPolicyCatalogIds({ enabledOnly })` (object key order).
pub fn policy_catalog_ids(policy: &ModelPolicy, enabled_only: bool) -> Vec<String> {
    policy
        .doc()
        .get("models")
        .and_then(Value::as_object)
        .map(|ms| {
            ms.iter()
                .filter(|(id, cfg)| {
                    is_catalog_model_id(id)
                        && (!enabled_only || cfg.get("enabled") != Some(&Value::Bool(false)))
                })
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default()
}

const FABLE_51_ID: &str = "claude-fable-5-1";
const FABLE_51_LEGACY_ID: &str = "claude-fable-5.1";
const OPUS_55_ID: &str = "claude-opus-5-5";
const OPUS_55_LEGACY_ID: &str = "claude-opus-5.5";
pub const CLAUDE_56_IDS: [(&str, &str); 2] = [
    ("claude-opus-5-6", "claude-opus-5.6"),
    ("claude-sonnet-5-6", "claude-sonnet-5.6"),
];
pub const DOTTED_IDS: [(&str, &str); 4] = [
    (FABLE_51_ID, FABLE_51_LEGACY_ID),
    (OPUS_55_ID, OPUS_55_LEGACY_ID),
    CLAUDE_56_IDS[0],
    CLAUDE_56_IDS[1],
];

pub fn canonical_worker_id(id: &str) -> &str {
    DOTTED_IDS
        .iter()
        .find(|(_, dotted)| *dotted == id)
        .map_or(id, |(canonical, _)| *canonical)
}

/// model-policy.mjs:1123 `filterPublicModelIds(workerIds)`.
pub fn filter_public_model_ids(policy: &ModelPolicy, worker_ids: &[String]) -> Vec<String> {
    let mode = policy
        .doc()
        .get("catalog_mode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("policy_only");
    if mode == "worker_only" {
        let mut ids: Vec<String> = Vec::new();
        for id in worker_ids.iter().filter(|s| !s.is_empty()) {
            let id = canonical_worker_id(id).to_owned();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let auto_off = policy.doc().pointer("/models/auto/enabled") == Some(&Value::Bool(false));
        if !auto_off && !ids.iter().any(|i| i == "auto") {
            ids.push("auto".into());
        }
        return ids;
    }
    policy_catalog_ids(policy, true)
}

const PARITY_EFFORT_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// `normalizeParityEfforts(list)`.
fn normalize_parity_efforts(list: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let token = if truthy(Some(item)) {
            js_lower(vm2_core::jscompat_local::string::js_trim(&to_js_string(
                Some(item),
            )))
        } else {
            String::new()
        };
        if token.is_empty()
            || !PARITY_EFFORT_ORDER.contains(&token.as_str())
            || out.contains(&token)
        {
            continue;
        }
        out.push(token);
    }
    out
}

/// `readThinkingTypeSupported(spec, key)`.
fn thinking_type_supported(spec: &Value, key: &str) -> bool {
    match spec {
        Value::Array(a) => a.iter().any(|v| {
            let s = if truthy(Some(v)) {
                to_js_string(Some(v))
            } else {
                String::new()
            };
            js_lower(vm2_core::jscompat_local::string::js_trim(&s)) == key
        }),
        Value::Object(o) => match o.get(key) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Object(v)) => v.get("supported") == Some(&Value::Bool(true)),
            _ => false,
        },
        _ => false,
    }
}

/// models.mjs:297 `formatAnthropicParityCapabilities(caps, { supportedEfforts, thinkingTypes })`.
pub fn format_parity_capabilities(
    caps: &Value,
    supported_efforts: Option<&[Value]>,
    thinking_types: Option<&Value>,
) -> Value {
    let raw = match caps {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    let g = |k: &str| raw.get(k);
    let is_true = |k: &str| g(k) == Some(&Value::Bool(true));
    let raw_effort_input: Option<Vec<Value>> = match supported_efforts {
        Some(l) => Some(l.to_vec()),
        None => g("supported_efforts").and_then(Value::as_array).cloned(),
    };
    let mut efforts: Vec<String> = Vec::new();
    let mut effort_supported = false;
    if g("supports_effort") != Some(&Value::Bool(false)) {
        if let Some(list) = &raw_effort_input {
            efforts = normalize_parity_efforts(list);
            effort_supported = !efforts.is_empty();
        } else if is_true("supports_effort") {
            efforts = ["low", "medium", "high", "xhigh", "max"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            effort_supported = true;
        }
    }
    let thinking_mode = g("thinking_mode");
    let base = g("supports_thinking") != Some(&Value::Bool(false))
        && thinking_mode != Some(&json!("none"));
    let (thinking, adaptive, enabled) = if let Some(tt) = thinking_types {
        let a = base && thinking_type_supported(tt, "adaptive");
        let e = base && thinking_type_supported(tt, "enabled");
        (base && (a || e), a, e)
    } else {
        let t = base
            && (is_true("supports_thinking")
                || truthy(thinking_mode)
                || is_true("supports_adaptive")
                || is_true("supports_interleaved"));
        let a = t
            && (is_true("supports_adaptive")
                || thinking_mode == Some(&json!("adaptive_only"))
                || thinking_mode == Some(&json!("adaptive_or_enabled")));
        let e =
            t && thinking_mode != Some(&json!("adaptive_only")) && !is_true("requires_adaptive");
        (t, a, e)
    };
    let has = |k: &str| effort_supported && efforts.iter().any(|e| e == k);
    let xhigh = has("xhigh") || has("max");
    let mut out = raw;
    if let Some(l) = supported_efforts {
        out.insert(
            "supported_efforts".into(),
            json!(normalize_parity_efforts(l)),
        );
    }
    out.insert(
        "thinking".into(),
        json!({
            "supported": thinking,
            "types": { "adaptive": { "supported": adaptive }, "enabled": { "supported": enabled } },
        }),
    );
    let mut effort = Map::new();
    effort.insert("supported".into(), json!(effort_supported));
    if has("minimal") {
        effort.insert("minimal".into(), json!({ "supported": true }));
    }
    effort.insert("low".into(), json!({ "supported": has("low") }));
    effort.insert("medium".into(), json!({ "supported": has("medium") }));
    effort.insert("high".into(), json!({ "supported": has("high") }));
    effort.insert("xhigh".into(), json!({ "supported": xhigh }));
    effort.insert("max".into(), json!({ "supported": xhigh }));
    out.insert("effort".into(), Value::Object(effort));
    Value::Object(out)
}

fn positive(v: Option<&Value>) -> Option<f64> {
    let n = to_number(v);
    (n.is_finite() && n > 0.0).then_some(n)
}

/// `a ?? b` over property reads.
fn coalesce<'a>(vals: &[Option<&'a Value>]) -> Option<&'a Value> {
    vals.iter().copied().flatten().find(|v| !v.is_null())
}

/// Resolve a `{ "supported": bool }` Anthropic `/v1/models` parity feature entry while preserving
/// any explicit nested object or flat boolean override stored in `caps`.
fn resolve_parity_feature(
    raw: &Map<String, Value>,
    nested_key: &str,
    flat_keys: &[&str],
    default: bool,
) -> Value {
    if let Some(Value::Object(obj)) = raw.get(nested_key) {
        if obj.get("supported").is_some_and(Value::is_boolean) {
            return Value::Object(obj.clone());
        }
    }
    for key in flat_keys {
        if let Some(Value::Bool(b)) = raw.get(*key) {
            return json!({ "supported": *b });
        }
    }
    json!({ "supported": default })
}

/// models.mjs:345 `buildAnthropicParityModelEntry(meta)`.
pub fn build_parity_entry(m: &Map<String, Value>) -> Value {
    let id = vm2_core::jscompat_local::string::js_trim(&if truthy(m.get("id")) {
        to_js_string(m.get("id"))
    } else {
        String::new()
    })
    .to_owned();
    let empty_map = Map::new();
    let empty = Value::Object(Map::new());
    let caps = m
        .get("capabilities")
        .filter(|v| v.is_object())
        .unwrap_or(&empty);
    let params = m.get("params").filter(|v| v.is_object()).unwrap_or(&empty);
    let arr = |v: Option<&Value>| v.and_then(Value::as_array).cloned();
    let supported_efforts = arr(m.get("supportedEfforts"))
        .or_else(|| arr(m.get("supported_efforts")))
        .or_else(|| arr(caps.get("supported_efforts")));
    let thinking_types = coalesce(&[m.get("thinkingTypes"), m.get("thinking_types")]);
    let max_input = positive(coalesce(&[
        m.get("max_input_tokens"),
        caps.get("max_input_tokens"),
        caps.get("context_window"),
    ]));
    let max_tokens = positive(coalesce(&[
        m.get("max_tokens"),
        caps.get("max_tokens"),
        params.get("max_tokens_cap"),
        params.get("max_tokens_default"),
        params.get("default_max_tokens"),
    ]));
    let owned_by = if truthy(m.get("owned_by")) {
        m["owned_by"].clone()
    } else {
        json!(match m.get("family").and_then(Value::as_str) {
            Some("codex") => "openai",
            Some("gemini") => "google",
            _ => "anthropic",
        })
    };
    let display = if truthy(m.get("display_name")) {
        m["display_name"].clone()
    } else if truthy(m.get("label")) {
        m["label"].clone()
    } else {
        json!(id)
    };
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    out.insert("object".into(), json!("model"));
    out.insert("type".into(), json!("model"));
    out.insert("display_name".into(), display);
    out.insert("owned_by".into(), owned_by.clone());
    if let Some(v) = m.get("family").filter(|v| !v.is_null()) {
        out.insert("family".into(), v.clone());
    }
    if let Some(Value::Bool(b)) = m.get("enabled") {
        out.insert("enabled".into(), json!(b));
    }
    for k in ["source", "created_at"] {
        if let Some(v) = m.get(k).filter(|v| !v.is_null()) {
            out.insert(k.into(), v.clone());
        }
    }
    if let Some(n) = max_input {
        out.insert("max_input_tokens".into(), num(n));
    }
    if let Some(n) = max_tokens {
        out.insert("max_tokens".into(), num(n));
    }
    let mut formatted_caps =
        format_parity_capabilities(caps, supported_efforts.as_deref(), thinking_types);
    if owned_by.as_str() == Some("anthropic") {
        if let Value::Object(ref mut cap_map) = formatted_caps {
            let raw_caps = caps.as_object().unwrap_or(&empty_map);
            cap_map.insert(
                "image_input".into(),
                resolve_parity_feature(
                    raw_caps,
                    "image_input",
                    &["supports_image", "supports_image_input"],
                    true,
                ),
            );
            cap_map.insert(
                "pdf_input".into(),
                resolve_parity_feature(
                    raw_caps,
                    "pdf_input",
                    &["supports_pdf", "supports_pdf_input"],
                    true,
                ),
            );
            cap_map.insert(
                "structured_outputs".into(),
                resolve_parity_feature(
                    raw_caps,
                    "structured_outputs",
                    &["supports_structured_outputs"],
                    true,
                ),
            );
            cap_map.insert(
                "context_management".into(),
                resolve_parity_feature(
                    raw_caps,
                    "context_management",
                    &["supports_context_management"],
                    true,
                ),
            );
        }
    }
    out.insert("capabilities".into(), formatted_caps);
    Value::Object(out)
}

/// models.mjs:408 `listOfficialModels()` with the catalog cache `source` and worker ids.
pub fn list_official_models(
    policy: &ModelPolicy,
    worker_ids: &[String],
    source: &str,
) -> Vec<Value> {
    filter_public_model_ids(policy, worker_ids)
        .into_iter()
        .map(|id| {
            let e = policy.entry(&id);
            let family = e.get("family").cloned().unwrap_or(Value::Null);
            let display = if truthy(e.get("display_name")) {
                e["display_name"].clone()
            } else {
                json!(id)
            };
            let mut meta = Map::new();
            meta.insert("id".into(), json!(id));
            meta.insert("display_name".into(), display);
            meta.insert(
                "owned_by".into(),
                json!(if family == json!("codex") {
                    "openai"
                } else {
                    "anthropic"
                }),
            );
            meta.insert("family".into(), family);
            meta.insert(
                "enabled".into(),
                json!(e.get("enabled") != Some(&Value::Bool(false))),
            );
            meta.insert("source".into(), json!(source));
            if let Some(c) = e.get("capabilities") {
                meta.insert("capabilities".into(), c.clone());
            }
            if let Some(p) = e.get("params") {
                meta.insert("params".into(), p.clone());
            }
            build_parity_entry(&meta)
        })
        .collect()
}

/// `gatewayModelCatalog({ groupType })` for a Claude-capable group: `{ object, data, source }`.
pub fn gateway_model_catalog(policy: &ModelPolicy, worker_ids: &[String], source: &str) -> Value {
    json!({
        "object": "list",
        "data": list_official_models(policy, worker_ids, source),
        "source": source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_parity_entries_advertise_image_pdf_structured_and_context_management() {
        let policy = ModelPolicy::seed_default("2026-12-22T00:00:00Z");
        let models = list_official_models(&policy, &[], "model-policy");
        for id in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-opus-5-5"] {
            let row = models
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert_eq!(
                row["capabilities"]["image_input"]["supported"], true,
                "{id}"
            );
            assert_eq!(row["capabilities"]["pdf_input"]["supported"], true, "{id}");
            assert_eq!(
                row["capabilities"]["structured_outputs"]["supported"], true,
                "{id}"
            );
            assert_eq!(
                row["capabilities"]["context_management"]["supported"], true,
                "{id}"
            );
            assert_eq!(row["capabilities"]["thinking"]["supported"], true, "{id}");
        }

        let haiku45 = models
            .iter()
            .find(|m| m["id"] == "claude-haiku-4-5-20251001")
            .expect("missing haiku 4.5");
        assert_eq!(haiku45["capabilities"]["image_input"]["supported"], true);
        assert_eq!(
            haiku45["capabilities"]["context_management"]["supported"],
            false
        );

        let mut custom = Map::new();
        custom.insert("id".into(), json!("claude-opus-5-6"));
        custom.insert("owned_by".into(), json!("anthropic"));
        custom.insert(
            "capabilities".into(),
            json!({
                "supports_image": false,
                "context_management": { "supported": true, "compact_20260112": { "supported": true } }
            }),
        );
        let built = build_parity_entry(&custom);
        assert_eq!(built["capabilities"]["image_input"]["supported"], false);
        assert_eq!(
            built["capabilities"]["context_management"]["compact_20260112"]["supported"],
            true
        );

        let mut gemini = Map::new();
        gemini.insert("id".into(), json!("gemini-4-neon"));
        gemini.insert("owned_by".into(), json!("google"));
        gemini.insert("family".into(), json!("gemini"));
        let built_gemini = build_parity_entry(&gemini);
        assert!(built_gemini["capabilities"].get("image_input").is_none());
    }
}
