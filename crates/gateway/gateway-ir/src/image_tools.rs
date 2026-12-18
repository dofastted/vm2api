//! Canonical GPT image tool models (`gpt-image-2*`) and `gpt_model_policy.image_tools`
//! enforcement helpers shared between control-plane catalog routes and the Rust data plane.
//!
//! 1:1 port of `legacy/node/src/lib/protocol/image-tool-models.mjs` and
//! `isImageToolModelEnabled` in `legacy/node/src/lib/protocol/gpt-model-policy.mjs`.

use serde_json::Value;

use crate::model::FlatToolDef;

/// Metadata for a gateway-managed GPT image model served via `/v1/images/*`,
/// `image-model-bridge`, and the Responses `image_generation` builtin tool.
#[derive(Clone, Copy, Debug)]
pub struct ImageToolModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub snapshots: &'static [&'static str],
    pub upstream_default: bool,
    pub sort: i64,
}

pub const IMAGE_TOOL_MODELS: &[ImageToolModelSpec] = &[
    ImageToolModelSpec {
        id: "gpt-image-2.6-flare",
        display_name: "GPT Image 2.6 Flare",
        snapshots: &[],
        upstream_default: true,
        sort: 10,
    },
    ImageToolModelSpec {
        id: "gpt-image-2.6-sunburst",
        display_name: "GPT Image 2.6 Sunburst",
        snapshots: &[],
        upstream_default: false,
        sort: 20,
    },
    ImageToolModelSpec {
        id: "gpt-image-2.5-flare",
        display_name: "GPT Image 2.5 Flare",
        snapshots: &["gpt-image-2.5-flare-2026-09-08"],
        upstream_default: false,
        sort: 30,
    },
    ImageToolModelSpec {
        id: "gpt-image-2.5-sunburst",
        display_name: "GPT Image 2.5 Sunburst",
        snapshots: &["gpt-image-2.5-sunburst-2026-09-08"],
        upstream_default: false,
        sort: 40,
    },
    ImageToolModelSpec {
        id: "gpt-image-2",
        display_name: "GPT Image 2",
        snapshots: &["gpt-image-2-2026-04-21"],
        upstream_default: false,
        sort: 50,
    },
];

/// Canonical id for a known image model or one of its snapshots; `None` otherwise.
/// Mirrors `canonicalImageToolModel` in `legacy/node/src/lib/protocol/image-tool-models.mjs`.
pub fn canonical_image_tool_model(id: &str) -> Option<&'static str> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let lower = bare.to_ascii_lowercase();
    for spec in IMAGE_TOOL_MODELS {
        if spec.id == lower || spec.snapshots.iter().any(|s| *s == lower) {
            return Some(spec.id);
        }
    }
    None
}

/// Extract an explicit `enabled` boolean from either `{"enabled": bool}` or a bare `bool`.
pub fn extract_image_tool_enabled(row: &Value) -> Option<bool> {
    row.get("enabled")
        .and_then(Value::as_bool)
        .or_else(|| row.as_bool())
}

/// Evaluates whether `id` is enabled in `gpt_model_policy.image_tools`.
///
/// Mirrors `isImageToolModelEnabled` in `legacy/node/src/lib/protocol/gpt-model-policy.mjs`:
/// - `None`: `id` is not a gateway-managed GPT image model (let upstream decide).
/// - `Some(false)`: known GPT image model explicitly disabled in `gpt_model_policy.image_tools`.
/// - `Some(true)`: known GPT image model enabled (or policy/entry absent, defaulting to enabled).
pub fn is_image_tool_model_enabled(gpt_policy: Option<&Value>, id: &str) -> Option<bool> {
    let canonical = canonical_image_tool_model(id)?;
    let Some(tools) = gpt_policy
        .and_then(|p| p.get("image_tools"))
        .and_then(Value::as_object)
    else {
        return Some(true);
    };
    if let Some(row) = tools.get(canonical) {
        if let Some(enabled) = extract_image_tool_enabled(row) {
            return Some(enabled);
        }
    }
    for (raw_key, row) in tools {
        if canonical_image_tool_model(raw_key) == Some(canonical) {
            if let Some(enabled) = extract_image_tool_enabled(row) {
                return Some(enabled);
            }
        }
    }
    Some(true)
}

/// Extracts non-empty `model` values from `body.tools[]` entries whose `type` is
/// `image_generation` or `image_gen`, preserving request order.
pub fn collect_image_generation_tool_models(body: &Value) -> Vec<String> {
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for tool in tools {
        let ty = tool.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "image_generation" || ty == "image_gen" {
            if let Some(model) = tool
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(model.to_owned());
            }
        }
    }
    out
}

/// Extracts non-empty `model` values from normalized `FlatToolDef` entries whose
/// server tool type is `image_generation` or `image_gen`.
pub fn collect_image_generation_tool_models_from_flat(tools: &[FlatToolDef]) -> Vec<String> {
    let mut out = Vec::new();
    for tool in tools {
        let ty = tool
            .server_tool_type
            .as_deref()
            .or_else(|| {
                tool.raw_server_spec
                    .as_ref()
                    .and_then(|s| s.get("type"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        if ty == "image_generation" || ty == "image_gen" {
            if let Some(model) = tool
                .raw_server_spec
                .as_ref()
                .and_then(|s| s.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(model.to_owned());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn is_image_tool_model_enabled_matches_legacy_semantics() {
        let policy = json!({
            "image_tools": {
                "gpt-image-2.6-flare": { "enabled": true },
                "gpt-image-2": { "enabled": false },
                "gpt-image-2.5-flare": false,
            }
        });
        assert_eq!(
            is_image_tool_model_enabled(Some(&policy), "gpt-image-2"),
            Some(false)
        );
        assert_eq!(
            is_image_tool_model_enabled(Some(&policy), "openai/GPT-IMAGE-2-2026-04-21/"),
            Some(false)
        );
        assert_eq!(
            is_image_tool_model_enabled(Some(&policy), "gpt-image-2.5-flare-2026-09-08"),
            Some(false)
        );
        assert_eq!(
            is_image_tool_model_enabled(Some(&policy), "gpt-image-2.6-flare"),
            Some(true)
        );
        // Omitted known model defaults to enabled.
        assert_eq!(
            is_image_tool_model_enabled(Some(&policy), "gpt-image-2.6-sunburst"),
            Some(true)
        );
        // Unknown / legacy models return None (let upstream decide).
        assert_eq!(
            is_image_tool_model_enabled(Some(&policy), "gpt-image-1"),
            None
        );
        assert_eq!(is_image_tool_model_enabled(Some(&policy), ""), None);
        // Missing policy defaults known models to enabled.
        assert_eq!(is_image_tool_model_enabled(None, "gpt-image-2"), Some(true));
    }

    #[test]
    fn collect_image_generation_tool_models_scans_all_matching_tools() {
        let body = json!({
            "tools": [
                { "type": "function", "name": "lookup" },
                { "type": "image_generation" },
                { "type": "image_generation", "model": " gpt-image-2.6-flare " },
                { "type": "image_gen", "model": "gpt-image-2-2026-04-21" }
            ]
        });
        assert_eq!(
            collect_image_generation_tool_models(&body),
            vec!["gpt-image-2.6-flare", "gpt-image-2-2026-04-21"]
        );
    }
}
