//! Read-only previews of the 设置 page.
//!
//! * `GET /api/panel/persona/preview-vars` (panel-routes.mjs:11143-11149): query validation here,
//!   the template constants from the [`super::PersonaPreview`] port.
//! * `POST /api/panel/anthropic/brand-sanitizer/preview` (panel-routes.mjs:11150-11176 +
//!   anthropic-brand-sanitizer.mjs:1298-1422 `previewAnthropicBrandSanitizer`): validation, config
//!   merge and the invariants here; the sanitiser itself is the authoritative upstream
//!   `gateway_sanitize::anthropic::AnthropicPreSanitizer::scrub_third_party_brands`, so the
//!   preview runs the exact same rules (including `custom_rules`) as live inference.

use super::deps;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::routing::js::tpl;
use crate::routing::validate::Bad;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get, post};
use gateway_ir::{
    AttemptDraft, FlatBlock, FlatItem, FlatToolDef, NormalizedFlatRequest, RoutingFacts,
    SystemDirective, WireProtocol,
};
use gateway_sanitize::anthropic::{AnthropicPreSanitizer, AnthropicSanitizerConfig};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_store::jscompat_local::utf16_len;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (
            Method::Get,
            "/api/panel/persona/preview-vars",
            get(persona_preview_vars),
        ),
        (
            Method::Post,
            "/api/panel/anthropic/brand-sanitizer/preview",
            post(brand_preview),
        ),
    ]
}

/// `url.searchParams.get(name)`.
fn query(meta: &crate::handlers::RequestMeta, name: &str) -> Option<String> {
    url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// `/^[a-z0-9][a-z0-9._:/\[\]-]{0,127}$/i`.
fn preview_model_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._:/[]-".contains(c))
}

/// `GET /api/panel/persona/preview-vars?timezone=&model=`.
async fn persona_preview_vars(
    State(state): State<PanelState>,
    Extension(meta): Extension<crate::handlers::RequestMeta>,
) -> Response {
    let d = match deps(&state) {
        Ok(d) => d,
        Err(r) => return *r,
    };
    let tz =
        vm2_core::routing::tz::valid_timezone_str(&query(&meta, "timezone").unwrap_or_default());
    let timezone = if tz.is_empty() { "UTC".to_owned() } else { tz };
    let raw = query(&meta, "model").unwrap_or_default();
    let raw = vm2_store::jscompat_local::js_trim(&raw);
    let model = if preview_model_ok(raw) {
        raw
    } else {
        "claude-sonnet-5-5"
    };
    match d.persona.preview_vars(&timezone, model) {
        Some(vars) => json(StatusCode::OK, &ok(json!({ "vars": vars }))),
        None => json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "ok": false, "error": { "code": "persona_preview_unavailable", "message": "persona template renderer is not available" } }),
        ),
    }
}

const CHANNELS: [&str; 3] = [
    "managed_third_party",
    "official_cc_passthrough",
    "anthropic_direct",
];
const MAX_PROMPT: usize = 65_536;
const MAX_TOOL_DESC: usize = 32_768;
const MAX_TOOL_NAME: usize = 128;

fn brand_err(message: impl Into<String>) -> Bad {
    crate::routing::validate::bad("invalid_anthropic_brand_sanitizer", message)
}

/// A string input (`undefined` → default; non-string → `<name> 必须是字符串`; UTF-16 length cap).
fn text_field(
    input: &Map<String, Value>,
    name: &str,
    default: &str,
    max: usize,
) -> Result<String, Bad> {
    match input.get(name) {
        None => Ok(default.to_owned()),
        Some(Value::String(s)) if utf16_len(s) > max => {
            Err(brand_err(format!("{name} 长度不能超过 {max} 字符")))
        }
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(brand_err(format!("{name} 必须是字符串"))),
    }
}

/// `/\b(?:Anthropic|Claude(?:\s+Code)?)\b/i` (ASCII word boundaries, ASCII case folding).
fn mentions_brand(text: &str) -> bool {
    let b = text.as_bytes();
    let word = |i: usize| {
        b.get(i)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
    };
    for needle in [&b"anthropic"[..], &b"claude"[..]] {
        let n = needle.len();
        if b.len() < n {
            continue;
        }
        for i in 0..=b.len() - n {
            if b[i..i + n].eq_ignore_ascii_case(needle) && (i == 0 || !word(i - 1)) && !word(i + n)
            {
                return true;
            }
        }
    }
    false
}

/// `previewAnthropicBrandSanitizer(input, savedRouting)`; `Err` = the thrown `TypeError`.
pub fn preview(input: &Map<String, Value>, saved_routing: &Value) -> Result<Value, Bad> {
    let channel = match input.get("channel") {
        None => "managed_third_party".to_owned(),
        Some(Value::String(s)) if CHANNELS.contains(&s.as_str()) => s.clone(),
        Some(v) => {
            return Err(brand_err(format!(
                "channel 必须是 {}，收到 {}",
                CHANNELS.join(" / "),
                tpl(Some(v))
            )));
        }
    };
    let system = text_field(input, "system", "", MAX_PROMPT)?;
    let user_message = text_field(input, "user_message", "", MAX_PROMPT)?;
    let tool_description = text_field(input, "tool_description", "", MAX_TOOL_DESC)?;
    let raw_tool_name = text_field(input, "tool_name", "sample_tool", MAX_TOOL_NAME)?;
    let trimmed = vm2_store::jscompat_local::js_trim(&raw_tool_name);
    let tool_name = if trimmed.is_empty() {
        "sample_tool".to_owned()
    } else {
        trimmed.to_owned()
    };

    let normalized_anthropic =
        vm2_core::routing::normalize::normalize_anthropic_routing(saved_routing.get("anthropic"));
    let saved = normalized_anthropic.get("brand_sanitizer");
    let effective = match input.get("config") {
        Some(patch) => {
            crate::routing::validate::brand_sanitizer_patch(patch, "config")?;
            // mergeAnthropicBrandSanitizerConfig(previous, patch)
            let base =
                vm2_core::routing::normalize::normalize_anthropic_brand_sanitizer_config(saved);
            let mut m = base.as_object().cloned().unwrap_or_default();
            if let Some(p) = patch.as_object() {
                for k in [
                    "enabled",
                    "scrub_third_party_agent_headers",
                    "replacement_mode",
                    "clean_competitor_brands",
                    "clean_open_source_models",
                    "sanitize_tools_description",
                    "custom_rules",
                ] {
                    if let Some(v) = p.get(k) {
                        m.insert(k.into(), v.clone());
                    }
                }
            }
            vm2_core::routing::normalize::normalize_anthropic_brand_sanitizer_config(Some(
                &Value::Object(m),
            ))
        }
        None => vm2_core::routing::normalize::normalize_anthropic_brand_sanitizer_config(saved),
    };
    let (has_system, has_user, has_tool) = (
        !system.is_empty(),
        !user_message.is_empty(),
        !tool_description.is_empty(),
    );
    let sentinel = json!({ "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] });
    let managed = channel == "managed_third_party";

    let mut ir_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-5",
        false,
    ));
    if has_system {
        ir_req
            .directives
            .push(SystemDirective::custom_leading(system.clone()));
    }
    if has_user {
        ir_req
            .items
            .push(FlatItem::user_text(0, user_message.clone()));
    }
    if has_tool {
        ir_req.tools.push(FlatToolDef::function(
            tool_name.clone(),
            Some(tool_description.clone()),
            sentinel.clone(),
        ));
    }
    ir_req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(ir_req));
    let sanitizer_cfg = effective
        .as_object()
        .map(AnthropicSanitizerConfig::from_brand_sanitizer_map)
        .unwrap_or_default();
    let scrub_headers = effective
        .get("scrub_third_party_agent_headers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if managed && (sanitizer_cfg.enabled || scrub_headers) {
        AnthropicPreSanitizer::new().scrub_third_party_brands(&mut draft, &sanitizer_cfg);
    }

    let after_system = if has_system {
        draft
            .directives()
            .first()
            .map(|d| d.text.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let after_user = if has_user {
        draft
            .items()
            .first()
            .and_then(|it| match &it.block {
                FlatBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let after_tool_def = if has_tool {
        draft.tools().first()
    } else {
        None
    };
    let after_tool = after_tool_def
        .and_then(|t| t.description.as_deref())
        .filter(|_| has_tool)
        .unwrap_or("")
        .to_owned();

    let before_joined = format!("{system}\n{user_message}\n{tool_description}");
    let after_joined = format!("{after_system}\n{after_user}\n{after_tool}");
    let preserved = !mentions_brand(&before_joined) || mentions_brand(&after_joined);
    let name_untouched =
        !has_tool || after_tool_def.map(|t| t.name.as_str()) == Some(tool_name.as_str());
    let stringify = vm2_core::jscompat_local::json::stringify;
    let schema_untouched = !has_tool
        || after_tool_def.map(|t| stringify(&t.input_schema)) == Some(stringify(&sentinel));
    let system_changed = after_system != system;
    let user_changed = after_user != user_message;
    let tool_changed = after_tool != tool_description;
    let unchanged = !system_changed && !user_changed && !tool_changed;

    let mut scopes_touched: Vec<&'static str> = Vec::new();
    if managed {
        if system_changed {
            scopes_touched.push("system");
        }
        if user_changed {
            scopes_touched.push("user_message");
        }
        if tool_changed {
            scopes_touched.push("tool_description");
        }
    }
    let mut rules_applied: Vec<&'static str> = Vec::new();
    if managed && !unchanged {
        if sanitizer_cfg.clean_competitor_brands {
            rules_applied.push("competitor_brands");
        }
        if sanitizer_cfg.clean_open_source_models {
            rules_applied.push("open_source_models");
        }
        if sanitizer_cfg.custom_rules.iter().any(|r| r.enabled) {
            rules_applied.push("custom_rules");
        }
    }

    Ok(json!({
        "read_only": true,
        "channel": channel,
        "exempt": !managed,
        "effective_config": effective,
        "before": { "system": system, "user_message": user_message, "tool_description": tool_description },
        "after": { "system": after_system, "user_message": after_user, "tool_description": after_tool },
        "changed": system_changed || user_changed || tool_changed,
        "system_changed": system_changed,
        "user_message_changed": user_changed,
        "tool_description_changed": tool_changed,
        "rules_applied": rules_applied,
        "scopes_touched": scopes_touched,
        "custom_matches": [],
        "invariants": {
            "official_cc_exempt": if channel == "official_cc_passthrough" { unchanged } else { true },
            "anthropic_direct_exempt": if channel == "anthropic_direct" { unchanged } else { true },
            "anthropic_claude_preserved": preserved,
            "tool_name_untouched": name_untouched,
            "tool_schema_untouched": schema_untouched,
        },
    }))
}

/// `POST /api/panel/anthropic/brand-sanitizer/preview` (body ≤ 512 KiB; unreadable → 400).
async fn brand_preview(State(state): State<PanelState>, body: Body) -> Response {
    let d = match deps(&state) {
        Ok(d) => d,
        Err(r) => return *r,
    };
    let body = crate::body::read_json_body(body, 512 * 1024).await.ok();
    let Some(Value::Object(input)) = body else {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "invalid_request", "message": "预览请求体必须是 JSON 对象" } }),
        );
    };
    let saved = d
        .routing
        .as_ref()
        .map(|rt| rt.current())
        .unwrap_or_else(|| std::sync::Arc::new(json!({})));
    match preview(&input, &saved) {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(e) => json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": e.code, "message": e.message } }),
        ),
    }
}
