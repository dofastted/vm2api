mod cache;
mod decoder;
mod headers;
mod messages;
mod persona_audit;
mod protocol;
mod session_envelope;
mod system_prompt;

pub use decoder::ClaudeUpstreamEventDecoder;
pub(crate) use headers::inline_tool_betas;
pub use headers::{build_ordered_anthropic_betas, build_ordered_anthropic_betas_full};
pub use persona_audit::{
    CcPersonaMaskAudit, PERSONA_HIDE_TOKEN_CHAR_DIVISOR, ZERO_CLI_BILLING_INPUT_TOKENS,
    build_cc_persona_mask_audit,
};
pub(crate) use protocol::{
    append_sanitized_anthropic_server_tool, convert_response_format_to_anthropic,
    ensure_additional_properties_false, has_assistant_without_signed_thinking_in_open_loop,
    has_unsigned_thinking_block_in_open_loop, sanitize_inline_anthropic_tool_definition,
    supports_adaptive_thinking_model,
};
#[cfg(test)]
pub(crate) use system_prompt::official_cc_model_line;
pub use system_prompt::{
    CC_2_1_337_SYSTEM_1_SDK, CC_2_1_337_SYSTEM_2_HARNESS, CC_CLI_IDENTITY,
    build_cc_2_1_337_system_3_guidance,
};

use cache::{apply_cc_2_1_337_rolling_cache_and_repair, extract_sanitized_top_level_cache_control};
use headers::{
    BETA_ADVANCED_TOOL_USE, BETA_CACHE_DIAGNOSIS, BETA_CACHING_SCOPE, BETA_COMPACT_20260112,
    BETA_COMPACT_20260904, BETA_CONTEXT_MGMT, BETA_DANGEROUS_TOOL_USE, BETA_EFFORT,
    BETA_EXTENDED_CACHE_TTL, BETA_FALLBACK_CREDIT, BETA_INTERLEAVED_THINKING,
    BETA_MID_CONV_CLEAR_AT, BETA_MID_CONV_TOOLS, BETA_PER_TURN_CONTROL, BETA_SERVER_SIDE_FALLBACK,
    BETA_SERVER_SIDE_FALLBACK_DEFAULT, BETA_STRUCTURED_OUTPUTS, BETA_TASK_BUDGETS,
    BETA_THINKING_BINDING, BETA_THINKING_DISPLAY_UPDATES, BETA_TOOL_PROVENANCE,
    build_cc_2_1_337_wire_headers_full, collect_cc_tool_telemetry, count_human_prompt_turns,
    detect_cc_builtin_task_kind, detect_required_compact_beta, draft_uses_advisor,
    has_non_empty_safeguards, inbound_has_anthropic_beta, resolve_cc_subagent_telemetry,
    wire_headers_to_headermap,
};
use messages::{
    assemble_cc_messages, ends_with_non_directive_assistant,
    extract_caller_pwd_from_env_directives, strip_caller_region,
};
use protocol::{
    OpenLoopThinkingState, build_cc_thinking_value, build_cc_tools_array,
    build_top_level_output_config, first_real_user_text_from_draft, model_rejects_per_turn_control,
    normalize_effort, resolve_cc_max_tokens, strip_1m_model_suffix, supports_effort_by_default,
};
use session_envelope::{build_cc_metadata, build_cc_transport_envelope, resolve_cc_session_uuid};
use system_prompt::{
    CONTINUE_FALLBACK_TEXT, build_cc_2_1_337_fixed_system_blocks_with_options,
    build_cc_2_1_337_minimal_official_blocks, build_custom_or_zero_system_blocks,
};

use crate::{BuildError, OutboundRequest, PlatformBuilder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CacheTtl, FlatBlock, SealedBlob, SlotContext, TargetChannel, VendorProto,
};
use gateway_proto::{
    compute_fingerprint_from_text_utf16, current_spec, min_cacheable_tokens, uuid_from_seed,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

pub const CC_NATIVE_VERSION: &str = "2.1.354";
pub const CC_MESSAGES_ENDPOINT_PATH: &str = "/v1/messages?beta=true";
pub const CC_COUNT_TOKENS_ENDPOINT_PATH: &str = "/v1/messages/count_tokens?beta=true";

pub fn native_output_baseline(draft: &AttemptDraft) -> u32 {
    let (model, _) = strip_1m_model_suffix(draft.effective_model());
    resolve_cc_max_tokens(&model.to_ascii_lowercase(), None, &draft.params().thinking)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CcNativeMessagesPayload {
    pub model: String,
    pub messages: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallbacks: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_credit_token: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safeguards: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_tags: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_geo: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    pub stream: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CcPromptMode {
    Official,
    OfficialFull,
    Zero,
    Custom,
}

fn normalize_cc_preset_name(raw: Option<&str>) -> &'static str {
    match raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("zero" | "0" | "replace" | "zero-inject" | "zero_inject") => "zero",
        Some("custom") => "custom",
        Some("official") => "official",
        _ => "official_full",
    }
}

fn resolve_cc_prompt_mode(draft: &AttemptDraft, ctx: &SlotContext) -> CcPromptMode {
    let base_mode = match normalize_cc_preset_name(ctx.persona_preset.as_deref()) {
        "zero" => CcPromptMode::Zero,
        "custom" => CcPromptMode::Custom,
        "official" => CcPromptMode::Official,
        _ => CcPromptMode::OfficialFull,
    };
    // Upgrade scrubbed third-party coding agents from `Zero`/`Custom` to `Official` so their
    // instructions park in `messages[0]` `<system-reminder>` and official identity occupies `system[]`.
    let requested_model = draft.facts().requested_model.trim();
    let is_anthropic_model = gateway_proto::is_anthropic_claude_model(draft.effective_model())
        && (requested_model.is_empty()
            || gateway_proto::is_anthropic_claude_model(requested_model));
    if matches!(
        ctx.channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    ) && matches!(base_mode, CcPromptMode::Zero | CcPromptMode::Custom)
        && !draft.facts().client_origin.is_verified_official_cc()
        && is_anthropic_model
        && draft
            .passthrough()
            .extra_fields
            .get("third_party_agent_system_scrubbed")
            .and_then(Value::as_bool)
            == Some(true)
    {
        return CcPromptMode::Official;
    }
    base_mode
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CcPromptEnvConfig {
    pub enabled: bool,
    pub instructions: bool,
    pub timezone: bool,
    pub locale: bool,
    pub model_extra: bool,
    pub timezone_value: Option<String>,
    pub locale_value: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CcPromptSectionsConfig {
    pub core_prompt: bool,
    pub behavior_guidance: bool,
    pub environment: CcPromptEnvConfig,
}

impl CcPromptSectionsConfig {
    pub fn default_for_preset(preset: &str) -> Self {
        match normalize_cc_preset_name(Some(preset)) {
            "official_full" => Self {
                core_prompt: true,
                behavior_guidance: true,
                environment: CcPromptEnvConfig {
                    enabled: true,
                    instructions: false,
                    timezone: false,
                    locale: false,
                    model_extra: false,
                    timezone_value: None,
                    locale_value: None,
                },
            },
            _ => Self::default(),
        }
    }

    pub fn from_routing_compat(routing_raw: &Value, preset: &str) -> Self {
        let key = normalize_cc_preset_name(Some(preset));
        if !matches!(key, "official" | "official_full") {
            return Self::default();
        }
        let compat = routing_raw.get("compatibility");
        let block_map = compat
            .and_then(|c| c.get("persona_block_presets"))
            .and_then(|m| m.get(key))
            .and_then(Value::as_object);

        let map_bool = |field: &str| -> Option<bool> {
            compat
                .and_then(|c| c.get(field))
                .and_then(|m| m.get(key))
                .and_then(Value::as_bool)
        };

        let is_full = key == "official_full";
        let core_prompt = block_map
            .and_then(|m| m.get("harness"))
            .and_then(Value::as_bool)
            .or_else(|| map_bool("persona_harness_presets"))
            .unwrap_or(is_full);
        let behavior_guidance = block_map
            .and_then(|m| m.get("guidance"))
            .and_then(Value::as_bool)
            .or_else(|| map_bool("persona_guidance_presets"))
            .unwrap_or(is_full);
        let env_master = map_bool("persona_env_presets").unwrap_or(is_full);
        let primary_env = env_master
            && block_map
                .and_then(|m| m.get("env"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
        let env_instructions =
            env_master && map_bool("persona_env_instructions_presets").unwrap_or(false);
        let env_timezone = env_master && map_bool("persona_timezone_presets").unwrap_or(false);
        let env_locale = env_master && map_bool("persona_locale_presets").unwrap_or(false);
        let env_model_extra = env_master && map_bool("model_env_extra_presets").unwrap_or(false);
        let effective_env_enabled = env_master
            && (primary_env || env_instructions || env_timezone || env_locale || env_model_extra);

        Self {
            core_prompt,
            behavior_guidance,
            environment: CcPromptEnvConfig {
                enabled: effective_env_enabled,
                instructions: env_instructions,
                timezone: env_timezone,
                locale: env_locale,
                model_extra: env_model_extra,
                timezone_value: None,
                locale_value: None,
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CcZeroBillingConfig {
    pub key: String,
    pub format: String,
    pub value: String,
}

impl Default for CcZeroBillingConfig {
    fn default() -> Self {
        Self {
            key: "prompt".to_owned(),
            format: "angle".to_owned(),
            value: CC_CLI_IDENTITY.to_owned(),
        }
    }
}

fn sanitize_zero_billing_key(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        || matches!(
            s.to_ascii_lowercase().as_str(),
            "cc_version"
                | "cc_entrypoint"
                | "cch"
                | "cc_prompt_id"
                | "cc_turn_origin"
                | "cc_prompt_index"
                | "cc_turn_index"
                | "cc_is_subagent"
                | "cc_prev_req"
                | "cc_prev_msg"
                | "cc_prev_prompt_index"
                | "cc_prev_turn_index"
                | "cc_dispatch_entrypoint"
                | "cc_workload"
        )
    {
        return None;
    }
    Some(s.to_owned())
}

fn sanitize_zero_billing_value(raw: &str) -> Option<String> {
    let val = raw.trim();
    if val.is_empty() || val.len() > 512 || val.contains(['\r', '\n', '\0', ';']) {
        return None;
    }
    let unwrapped = val
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(val);
    Some(unwrapped.to_owned())
}

fn parse_zero_billing_from_template(blocks: &[Value]) -> Option<(String, String, Option<String>)> {
    for block in blocks {
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            continue;
        };
        let is_billing_id = block.get("id").and_then(Value::as_str) == Some("billing");
        let lower = text.to_ascii_lowercase();
        let has_macro = lower.contains("{{") && lower.contains("billing");
        if !is_billing_id && !has_macro {
            continue;
        }
        let mut rest = text.trim();
        while let Some(open) = rest.find("{{") {
            let Some(close_rel) = rest[open..].find("}}") else {
                break;
            };
            let inner = rest[open + 2..open + close_rel].trim().to_ascii_lowercase();
            if inner == "billing" || inner == "billing_semi" {
                rest = rest[open + close_rel + 2..].trim_start();
            } else {
                break;
            }
        }
        for seg in rest.split(';') {
            let seg = seg.trim();
            let Some((raw_k, raw_v)) = seg.split_once('=') else {
                continue;
            };
            let Some(key) = sanitize_zero_billing_key(raw_k) else {
                continue;
            };
            let v_trim = raw_v.trim();
            let (fmt, inner_v) =
                if let Some(inner) = v_trim.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                    ("angle".to_owned(), inner.trim())
                } else {
                    ("bare".to_owned(), v_trim)
                };
            let value = if inner_v.starts_with("{{") && inner_v.ends_with("}}") {
                let macro_name = inner_v[2..inner_v.len() - 2].trim().to_ascii_lowercase();
                if macro_name == "identity_cli" || macro_name == "identity" {
                    Some(CC_CLI_IDENTITY.to_owned())
                } else {
                    None
                }
            } else if inner_v.contains("{{") {
                None
            } else {
                sanitize_zero_billing_value(inner_v)
            };
            return Some((key, fmt, value));
        }
    }
    None
}

impl CcZeroBillingConfig {
    pub fn from_routing_compat(routing_raw: &Value) -> Self {
        let mut cfg = Self::default();
        let Some(compat) = routing_raw.get("compatibility") else {
            return cfg;
        };
        if let Some((tpl_k, tpl_fmt, tpl_val)) = compat
            .get("persona_templates")
            .and_then(|pt| pt.get("zero"))
            .and_then(Value::as_array)
            .and_then(|arr| parse_zero_billing_from_template(arr))
        {
            cfg.key = tpl_k;
            cfg.format = tpl_fmt;
            if let Some(v) = tpl_val {
                cfg.value = v;
            }
        }
        if let Some(k) = compat
            .get("zero_billing_key")
            .and_then(Value::as_str)
            .and_then(sanitize_zero_billing_key)
        {
            cfg.key = k;
        }
        if let Some(fmt) = compat
            .get("zero_billing_format")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .filter(|s| s == "angle" || s == "bare")
        {
            cfg.format = fmt;
        }
        if let Some(val) = compat
            .get("zero_billing_value")
            .and_then(Value::as_str)
            .and_then(sanitize_zero_billing_value)
        {
            cfg.value = val;
        }
        cfg
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CcNativeBuildOptions {
    pub emit_fixed_system_on_crag: bool,
    pub crag_count_tokens_prompt_spec_v1: bool,
    pub bearer_token: Option<String>,
    pub environment_date: Option<String>,
    pub environment_os_version: Option<String>,
    pub eager_tool_streaming: Option<bool>,
    pub thinking_display_passthrough: bool,
    pub prompt_sections: Option<CcPromptSectionsConfig>,
    pub zero_billing: Option<CcZeroBillingConfig>,
    pub outbound_session_mode: Option<String>,
    pub session_id_seed: Option<String>,
    pub slot_epoch: u64,
    pub outbound_epoch: Option<String>,
    pub scheduler_session_id: Option<String>,
    pub strict_passthrough: bool,
    pub client_discriminator: Option<String>,
    pub cache_ttl: Option<CacheTtl>,
    pub cache_breakpoints_none: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ConfiguredCcNativeBuilder {
    pub options: CcNativeBuildOptions,
}

impl ConfiguredCcNativeBuilder {
    pub fn new(options: CcNativeBuildOptions) -> Self {
        Self { options }
    }
}

impl PlatformBuilder for ConfiguredCcNativeBuilder {
    type NativePayload = CcNativeMessagesPayload;

    fn builder_name(&self) -> &'static str {
        "cc_native_2_1_337"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        CcNativeBuilder.fill_with_options(draft, ctx, &self.options)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CcNativeBuilder;

impl CcNativeBuilder {
    pub fn new() -> Self {
        Self
    }

    pub fn configured(options: CcNativeBuildOptions) -> ConfiguredCcNativeBuilder {
        ConfiguredCcNativeBuilder::new(options)
    }

    pub fn fill_with_options(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
        opts: &CcNativeBuildOptions,
    ) -> Result<OutboundRequest<CcNativeMessagesPayload>, BuildError> {
        let spec = current_spec();
        let is_count_tokens = draft.semantics().is_count_tokens;

        let raw_model = ctx
            .model_override
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| draft.effective_model())
            .trim();
        if raw_model.is_empty() {
            return Err(BuildError::InvalidDraft(
                "target model cannot be empty".to_owned(),
            ));
        }
        let (stripped_model, wants_1m_context) = strip_1m_model_suffix(raw_model);
        let wire_model =
            gateway_proto::normalize_claude_dotted_model_alias(&stripped_model).into_owned();
        let model_lower = wire_model.to_ascii_lowercase();
        let is_auto_model = model_lower == "auto";
        let is_legacy_haiku = model_lower.contains("3-5-haiku")
            || model_lower.contains("haiku-3-5")
            || model_lower.contains("claude-3-haiku");
        let is_haiku_4_5 = !is_legacy_haiku
            && model_lower.contains("haiku")
            && !model_lower.contains("haiku-5")
            && !model_lower.contains("5-haiku");

        let prompt_mode = resolve_cc_prompt_mode(draft, ctx);
        let is_official_cc_inbound = false;
        let is_shm_channel = ctx.channel == TargetChannel::CcNativeShm;
        let is_crag_native_channel = matches!(
            ctx.channel,
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
        );
        let emit_fixed_opt = opts.emit_fixed_system_on_crag
            || draft
                .passthrough()
                .extra_fields
                .get("emit_fixed_system")
                .and_then(Value::as_bool)
                == Some(true);

        let mut rejected_betas: HashSet<String> = ctx
            .sticky_rejected_betas
            .iter()
            .map(|b| b.trim().to_ascii_lowercase())
            .filter(|b| !b.is_empty())
            .collect();
        if is_count_tokens {
            rejected_betas.insert(BETA_TOOL_PROVENANCE.to_owned());
            rejected_betas.insert(BETA_DANGEROUS_TOOL_USE.to_owned());
        }

        let builtin_task_kind =
            detect_cc_builtin_task_kind(draft, prompt_mode, is_crag_native_channel);
        let subagent_telemetry =
            resolve_cc_subagent_telemetry(draft, is_crag_native_channel, builtin_task_kind);
        let is_compaction_class = subagent_telemetry.code_request_class == "compaction";
        let is_non_main_class = !matches!(
            subagent_telemetry.code_request_class,
            "main" | "subagent" | "workflow" | "compaction"
        );
        let max_tokens = resolve_cc_max_tokens(
            &model_lower,
            draft.params().max_tokens,
            &draft.params().thinking,
        );
        let open_loop_thinking = OpenLoopThinkingState {
            unsigned_assistant: has_assistant_without_signed_thinking_in_open_loop(draft, ctx),
            unsigned_thinking_block: has_unsigned_thinking_block_in_open_loop(draft),
        };
        let forced_tool_choice =
            !draft.tools().is_empty() && crate::is_forced_tool_choice(draft.tool_choice());
        let mut thinking_val = if is_non_main_class || forced_tool_choice {
            None
        } else {
            build_cc_thinking_value(
                &model_lower,
                draft.params(),
                opts.thinking_display_passthrough,
                max_tokens,
                is_official_cc_inbound,
                open_loop_thinking,
                is_count_tokens,
            )
        };
        let thinking_display_updates = thinking_val
            .as_ref()
            .and_then(|t| t.get("display"))
            .and_then(Value::as_str)
            == Some("updates");

        let has_advisor_tool = draft_uses_advisor(draft);
        let compact_beta = detect_required_compact_beta(draft, !is_crag_native_channel);
        let wants_structured_outputs = draft
            .params()
            .response_format
            .as_ref()
            .and_then(convert_response_format_to_anthropic)
            .is_some()
            || draft.tools().iter().any(|t| t.strict == Some(true));
        let top_level_task_budget = draft
            .passthrough()
            .extra_fields
            .get("output_config_task_budget")
            .filter(|v| !v.is_null());

        let mut active_betas = build_ordered_anthropic_betas_full(
            &model_lower,
            is_auto_model,
            is_legacy_haiku,
            is_haiku_4_5,
            has_advisor_tool,
            thinking_display_updates,
            compact_beta,
            wants_structured_outputs,
            wants_1m_context,
            &rejected_betas,
        );
        let allow_inbound_beta_override = !is_crag_native_channel;
        // Compaction omits `extended-cache-ttl`; `fallbacks == "default"` uses `2026-07-01` vs `2026-06-01`
        // (mutually exclusive); `fallback-credit` requires compaction or a non-empty token.
        let fallbacks_val = draft.passthrough().extra_fields.get("fallbacks");
        let is_default_fallbacks = fallbacks_val
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim() == "default");
        let has_non_empty_array_fallbacks = fallbacks_val
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        let server_side_fallback_beta = if is_default_fallbacks {
            Some(BETA_SERVER_SIDE_FALLBACK_DEFAULT)
        } else if is_compaction_class || has_non_empty_array_fallbacks {
            Some(BETA_SERVER_SIDE_FALLBACK)
        } else {
            None
        };
        let has_fallback_credit_token = draft
            .passthrough()
            .extra_fields
            .get("fallback_credit_token")
            .is_some_and(|v| match v {
                Value::Null => false,
                Value::String(s) => !s.trim().is_empty(),
                Value::Array(arr) => !arr.is_empty(),
                Value::Object(map) => !map.is_empty(),
                _ => true,
            });
        let emit_fallback_credit_beta = is_compaction_class || has_fallback_credit_token;
        if !is_count_tokens && is_compaction_class {
            active_betas.retain(|b| !b.eq_ignore_ascii_case(BETA_EXTENDED_CACHE_TTL));
        }
        if !is_count_tokens && (server_side_fallback_beta.is_some() || emit_fallback_credit_beta) {
            let mut insert_pos = active_betas
                .iter()
                .position(|b| b.eq_ignore_ascii_case(BETA_EFFORT))
                .map(|idx| idx + 1)
                .unwrap_or(active_betas.len());
            for fb_beta in server_side_fallback_beta
                .into_iter()
                .chain(emit_fallback_credit_beta.then_some(BETA_FALLBACK_CREDIT))
            {
                if !rejected_betas.contains(fb_beta)
                    && !active_betas.iter().any(|b| b.eq_ignore_ascii_case(fb_beta))
                {
                    active_betas.insert(insert_pos, fb_beta.to_owned());
                    insert_pos += 1;
                }
            }
        }
        if !is_count_tokens
            && !rejected_betas.contains(BETA_DANGEROUS_TOOL_USE)
            && (has_non_empty_safeguards(draft)
                || (allow_inbound_beta_override
                    && inbound_has_anthropic_beta(draft, BETA_DANGEROUS_TOOL_USE)))
            && !active_betas
                .iter()
                .any(|b| b.eq_ignore_ascii_case(BETA_DANGEROUS_TOOL_USE))
        {
            active_betas.push(BETA_DANGEROUS_TOOL_USE.to_owned());
        }
        if top_level_task_budget.is_some()
            && !rejected_betas.contains(BETA_TASK_BUDGETS)
            && !active_betas.iter().any(|b| b == BETA_TASK_BUDGETS)
        {
            active_betas.push(BETA_TASK_BUDGETS.to_owned());
        }
        if (open_loop_thinking.unsigned_assistant || is_non_main_class || forced_tool_choice)
            && thinking_val.is_none()
        {
            active_betas.retain(|b| {
                let lower = b.to_ascii_lowercase();
                !lower.starts_with("thinking-") && lower != BETA_INTERLEAVED_THINKING
            });
        }
        let inbound_has_binding_beta = allow_inbound_beta_override
            && draft
                .passthrough()
                .extra_fields
                .get("inbound_anthropic_betas")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|b| {
                        b.as_str()
                            .is_some_and(|s| s.trim().eq_ignore_ascii_case(BETA_THINKING_BINDING))
                    })
                });
        if draft.params().thinking_block_binding.is_some()
            && inbound_has_binding_beta
            && !rejected_betas.contains(BETA_THINKING_BINDING)
            && !active_betas
                .iter()
                .any(|b| b.eq_ignore_ascii_case(BETA_THINKING_BINDING))
        {
            active_betas.push(BETA_THINKING_BINDING.to_owned());
        }
        let active_beta_lower: HashSet<String> = active_betas
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .collect();
        if let Some(Value::Object(ref mut th_obj)) = thinking_val {
            if th_obj.get("display").and_then(Value::as_str) == Some("updates")
                && !active_beta_lower.contains(BETA_THINKING_DISPLAY_UPDATES)
            {
                th_obj.insert("display".to_owned(), json!("omitted"));
            }
            if let Some(binding) = draft
                .params()
                .thinking_block_binding
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if active_beta_lower.contains(BETA_THINKING_BINDING) {
                    th_obj.insert(
                        "block_binding".to_owned(),
                        Value::String(binding.to_owned()),
                    );
                }
            }
        }

        let allow_per_turn_control = active_beta_lower.contains(BETA_PER_TURN_CONTROL)
            && !is_auto_model
            && !is_haiku_4_5
            && !model_rejects_per_turn_control(&model_lower);
        let allow_mid_conv_clear_at = active_beta_lower.contains(BETA_MID_CONV_CLEAR_AT);
        let allow_mid_conv_tools = active_beta_lower.contains(BETA_MID_CONV_TOOLS);
        let allow_effort =
            active_beta_lower.contains(BETA_EFFORT) && !is_legacy_haiku && !is_haiku_4_5;
        let allow_caching_scope = active_beta_lower.contains(BETA_CACHING_SCOPE);
        let allow_extended_ttl = active_beta_lower.contains(BETA_EXTENDED_CACHE_TTL);
        let allow_context_mgmt = active_beta_lower.contains(BETA_CONTEXT_MGMT);
        let allow_diagnostics =
            active_beta_lower.contains(BETA_CACHE_DIAGNOSIS) && !is_legacy_haiku;
        let allow_dangerous_tool_use =
            !is_count_tokens && active_beta_lower.contains(BETA_DANGEROUS_TOOL_USE);

        let default_ttl = if !allow_extended_ttl {
            CacheTtl::FiveMin
        } else {
            opts.cache_ttl.unwrap_or(CacheTtl::OneHour)
        };

        // Sample `fp3` from the first real user text BEFORE prepending `<system-reminder>` blocks.
        let pre_sampled_user_text = first_real_user_text_from_draft(draft);

        let resolved_effort = if allow_effort {
            normalize_effort(draft.params().effort.as_deref()).or_else(|| {
                if !is_official_cc_inbound && supports_effort_by_default(&model_lower) {
                    Some(if is_auto_model { "high" } else { "medium" }.to_owned())
                } else {
                    None
                }
            })
        } else {
            None
        };

        // Resolve `caller_cwd` before `assemble_cc_messages` strips `OfficialEnvBlock`; never fabricate `"/tmp/workspace"`.
        let mut outbound_caller_cwd: Option<String> = if draft.caller_cwd_resolved {
            draft
                .outbound_caller_cwd
                .as_deref()
                .and_then(gateway_ir::validate_caller_cwd)
        } else {
            gateway_ir::extract_caller_cwd_from_draft(draft)
        };
        let strip_caller_env_region = is_crag_native_channel
            && builtin_task_kind.is_none()
            && prompt_mode != CcPromptMode::Zero;
        let cleaned_draft = strip_caller_env_region
            .then(|| strip_caller_region(draft))
            .flatten();
        let draft = cleaned_draft.as_ref().unwrap_or(draft);
        if strip_caller_env_region && outbound_caller_cwd.is_none() {
            outbound_caller_cwd = extract_caller_pwd_from_env_directives(draft);
        }
        let local_render_cwd = Some(
            outbound_caller_cwd
                .as_deref()
                .or_else(|| {
                    ctx.virtual_cwd
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("/workspace"),
        );
        let (mut messages, used_synthetic_continue_for_fp3) = assemble_cc_messages(
            draft,
            None,
            prompt_mode,
            builtin_task_kind,
            is_shm_channel,
            allow_per_turn_control,
            allow_mid_conv_clear_at,
            allow_mid_conv_tools,
            allow_effort,
            default_ttl,
            &rejected_betas,
            &spec,
        );

        let fp3_source_text = match pre_sampled_user_text {
            Some(real_text) => real_text,
            None if used_synthetic_continue_for_fp3 => CONTINUE_FALLBACK_TEXT,
            None => "",
        };

        // Append a `user` continuation if `last_is_turn` or adaptive thinking ends on `assistant` to prevent prefill.
        let adaptive_thinking_active = thinking_val
            .as_ref()
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            == Some("adaptive");
        let clear_thinking_supported =
            crate::api_direct::is_anthropic_clear_thinking_supported(thinking_val.as_ref());
        if (draft.semantics().last_is_turn || adaptive_thinking_active)
            && ends_with_non_directive_assistant(&messages)
        {
            messages.push(json!({
                "role": "user",
                "content": [{"type": "text", "text": CONTINUE_FALLBACK_TEXT}]
            }));
        }

        crate::repair_outbound_anthropic_tool_pairs(&mut messages);

        let entrypoint = "cli";

        // Delegate `system` (`None`) to CRAG on `/v1/messages`, and on `count_tokens` only when the slot
        // advertises `crag_count_tokens_prompt_spec_v1` (pre-upgrade kernels need fixed blocks to avoid undercounting).
        let delegate_system_to_crag = is_crag_native_channel
            && !emit_fixed_opt
            && (!is_count_tokens || opts.crag_count_tokens_prompt_spec_v1);
        let mut system_blocks = match prompt_mode {
            CcPromptMode::Zero | CcPromptMode::Custom => {
                build_custom_or_zero_system_blocks(draft, prompt_mode, default_ttl)
            }
            CcPromptMode::Official | CcPromptMode::OfficialFull => {
                if delegate_system_to_crag {
                    None
                } else {
                    let preset_name = match prompt_mode {
                        CcPromptMode::Official => "official",
                        _ => "official_full",
                    };
                    let resolved_sections = opts
                        .prompt_sections
                        .clone()
                        .unwrap_or_else(|| CcPromptSectionsConfig::default_for_preset(preset_name));
                    let fp3 =
                        compute_fingerprint_from_text_utf16(fp3_source_text, CC_NATIVE_VERSION);
                    if resolved_sections.core_prompt || resolved_sections.behavior_guidance {
                        let full = build_cc_2_1_337_fixed_system_blocks_with_options(
                            &fp3,
                            &model_lower,
                            local_render_cwd,
                            allow_caching_scope,
                            default_ttl,
                            entrypoint,
                            subagent_telemetry.is_subagent,
                        );
                        let mut blocks = Vec::with_capacity(full.len());
                        blocks.push(full[0].clone());
                        blocks.push(full[1].clone());
                        if resolved_sections.core_prompt {
                            blocks.push(full[2].clone());
                        }
                        if resolved_sections.behavior_guidance {
                            blocks.push(full[3].clone());
                        }
                        if opts.cache_breakpoints_none {
                            for block in &mut blocks {
                                if let Some(obj) = block.as_object_mut() {
                                    obj.remove("cache_control");
                                }
                            }
                        }
                        Some(blocks)
                    } else {
                        Some(build_cc_2_1_337_minimal_official_blocks(
                            &fp3,
                            subagent_telemetry.is_subagent,
                        ))
                    }
                }
            }
        };

        if let Some(enum_values) = draft
            .params()
            .response_format
            .as_ref()
            .and_then(crate::enum_response_format_values)
        {
            let directive = crate::format_enum_response_directive(&enum_values);
            if delegate_system_to_crag && system_blocks.is_none() {
                if let Some(first_user) = messages
                    .iter_mut()
                    .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                {
                    let rem_block = json!({
                        "type": "text",
                        "text": format!("<system-reminder>\n{directive}\n</system-reminder>"),
                    });
                    if let Some(arr) = first_user.get_mut("content").and_then(Value::as_array_mut) {
                        arr.insert(0, rem_block);
                    }
                }
            } else {
                system_blocks
                    .get_or_insert_with(Vec::new)
                    .push(json!({ "type": "text", "text": directive }));
            }
        }

        let eager_streaming = opts.eager_tool_streaming.unwrap_or(false);
        let mut tools_val =
            build_cc_tools_array(draft, eager_streaming, default_ttl, &rejected_betas, &spec)?;

        let mut top_level_cache_control = extract_sanitized_top_level_cache_control(
            &draft.passthrough().extra_fields,
            default_ttl,
            allow_extended_ttl,
        );
        let is_multi_turn = draft.first_assistant_index().is_some();
        let system_is_gateway_injected = matches!(
            prompt_mode,
            CcPromptMode::Official | CcPromptMode::OfficialFull
        );
        let reserved_gateway_system_breakpoints = if system_is_gateway_injected
            && system_blocks.is_none()
        {
            let preset_name = match prompt_mode {
                CcPromptMode::Official => "official",
                _ => "official_full",
            };
            let resolved_sections = opts
                .prompt_sections
                .clone()
                .unwrap_or_else(|| CcPromptSectionsConfig::default_for_preset(preset_name));
            usize::from(resolved_sections.core_prompt)
                + usize::from(
                    resolved_sections.behavior_guidance || resolved_sections.environment.enabled,
                )
        } else {
            0
        };
        let implicit_cache_minimum = (!draft.semantics().has_client_cache_marks
            && reserved_gateway_system_breakpoints == 0)
            .then(|| min_cacheable_tokens(&model_lower) as u64);
        apply_cc_2_1_337_rolling_cache_and_repair(
            &mut tools_val,
            &mut system_blocks,
            &mut messages,
            &mut top_level_cache_control,
            is_official_cc_inbound,
            is_multi_turn,
            system_is_gateway_injected,
            reserved_gateway_system_breakpoints,
            implicit_cache_minimum,
            default_ttl,
            allow_caching_scope,
            allow_extended_ttl,
            !opts.cache_breakpoints_none,
        );

        let session_uuid = resolve_cc_session_uuid(draft, ctx, opts);
        let prompt_uuid = if is_crag_native_channel {
            let human_turns = count_human_prompt_turns(draft);
            uuid_from_seed(&format!("cc-prompt-2.1.337:{session_uuid}:{human_turns}")).to_string()
        } else {
            draft
                .passthrough()
                .extra_fields
                .get("inbound_cc_prompt_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let human_turns = count_human_prompt_turns(draft);
                    uuid_from_seed(&format!("cc-prompt-2.1.337:{session_uuid}:{human_turns}"))
                        .to_string()
                })
        };
        let request_uuid = uuid::Uuid::new_v4().to_string();
        let metadata_val = if is_count_tokens {
            None
        } else {
            Some(build_cc_metadata(draft, ctx, &session_uuid))
        };

        let allow_compact_20260112 = !rejected_betas.contains(BETA_COMPACT_20260112);
        let allow_compact_20260904 = !rejected_betas.contains(BETA_COMPACT_20260904);
        let has_compaction_history = draft.items().iter().any(|item| {
            matches!(
                &item.block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                    ..
                } if payload.get("type").and_then(Value::as_str) == Some("compaction")
            )
        });
        let need_auto_compact_20260112 = has_compaction_history
            && compact_beta == Some(BETA_COMPACT_20260112)
            && allow_compact_20260112;
        let mut context_management_val = if is_count_tokens || !allow_context_mgmt {
            None
        } else if let Some(mut existing) = draft.passthrough().anthropic_context_management.clone()
        {
            if !clear_thinking_supported || !allow_compact_20260112 || !allow_compact_20260904 {
                if let Some(edits) = existing.get_mut("edits").and_then(Value::as_array_mut) {
                    edits.retain(|e| {
                        let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
                        if !clear_thinking_supported && ty.starts_with("clear_thinking_") {
                            return false;
                        }
                        if !allow_compact_20260112 && ty.eq_ignore_ascii_case("compact_20260112") {
                            return false;
                        }
                        if !allow_compact_20260904 && ty.eq_ignore_ascii_case("compact_20260904") {
                            return false;
                        }
                        true
                    });
                    if edits.is_empty() {
                        existing = Value::Null;
                    }
                }
            }
            (!existing.is_null()).then_some(existing)
        } else if clear_thinking_supported {
            Some(json!({
                "edits": [
                    {
                        "type": "clear_thinking_20251015",
                        "keep": "all"
                    }
                ]
            }))
        } else {
            None
        };
        if need_auto_compact_20260112 && !is_count_tokens && allow_context_mgmt {
            let cm = context_management_val.get_or_insert_with(|| json!({ "edits": [] }));
            if let Some(edits) = cm.get_mut("edits").and_then(Value::as_array_mut) {
                let has_compact_edit = edits.iter().any(|e| {
                    e.get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|ty| ty.starts_with("compact_"))
                });
                if !has_compact_edit {
                    edits.push(json!({ "type": "compact_20260112" }));
                }
            }
        }

        let allow_task_budgets = active_beta_lower.contains(BETA_TASK_BUDGETS);
        let output_config_val = build_top_level_output_config(
            resolved_effort.as_deref(),
            draft.params().response_format.as_ref(),
            allow_task_budgets
                .then_some(top_level_task_budget)
                .flatten(),
            is_count_tokens,
        );

        let diagnostics_val = if is_count_tokens || !allow_diagnostics {
            None
        } else if ctx.slot_switched || ctx.session_purified {
            // Switched/purified sessions must drop caller `previous_message_id` (may point at old slot).
            let mut reset = draft
                .passthrough()
                .anthropic_diagnostics
                .clone()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let chained = if ctx.slot_switched {
                None
            } else {
                ctx.previous_message_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            if let Some(obj) = reset.as_object_mut() {
                obj.insert(
                    "previous_message_id".to_owned(),
                    chained.map_or(Value::Null, |s| Value::String(s.to_owned())),
                );
            }
            Some(reset)
        } else if let Some(existing) = draft
            .passthrough()
            .anthropic_diagnostics
            .clone()
            .filter(|d| !d.get("previous_message_id").is_none_or(Value::is_null))
        {
            Some(existing)
        } else if let Some(prev_id) = ctx
            .previous_message_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(json!({ "previous_message_id": prev_id }))
        } else if let Some(existing) = draft.passthrough().anthropic_diagnostics.clone() {
            Some(existing)
        } else {
            Some(json!({ "previous_message_id": Value::Null }))
        };

        let stream_flag = if is_count_tokens {
            false
        } else if matches!(
            ctx.channel,
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
        ) {
            true
        } else {
            draft.facts().stream
        };

        let extra = &draft.passthrough().extra_fields;
        let speed = draft
            .params()
            .speed
            .as_deref()
            .map(|s| Value::String(s.to_owned()))
            .or_else(|| extra.get("speed").filter(|v| !v.is_null()).cloned())
            .filter(|_| !gateway_proto::is_claude_56_model_id(&model_lower));
        let service_tier = extra
            .get("service_tier")
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| {
                if speed.is_none() {
                    draft
                        .params()
                        .service_tier
                        .as_deref()
                        .map(|s| Value::String(s.to_owned()))
                } else {
                    None
                }
            });
        let safeguards = if allow_dangerous_tool_use {
            draft.passthrough().safeguards.clone()
        } else {
            None
        };
        let thread = extra.get("thread").filter(|v| !v.is_null()).cloned();
        let thread_id = extra.get("thread_id").filter(|v| !v.is_null()).cloned();
        let fallbacks = extra.get("fallbacks").filter(|v| !v.is_null()).cloned();
        let fallback_credit_token = extra
            .get("fallback_credit_token")
            .filter(|v| !v.is_null())
            .cloned();
        let request_tags = extra.get("request_tags").filter(|v| !v.is_null()).cloned();
        let mcp_servers = extra.get("mcp_servers").filter(|v| !v.is_null()).cloned();
        let container = extra.get("container").filter(|v| !v.is_null()).cloned();
        let inference_geo = extra.get("inference_geo").filter(|v| !v.is_null()).cloned();

        if let Some(rectified) = gateway_proto::rectify_anthropic_tool_references(
            &messages,
            tools_val.as_deref().unwrap_or_default(),
        ) {
            messages = rectified;
        }
        // Keep advanced-tool-use in its normal wire slot if only an inline tool requires it.
        let inline_betas = inline_tool_betas(&messages, &spec);
        if !is_count_tokens
            && draft.tools().is_empty()
            && !inline_betas.contains(&BETA_ADVANCED_TOOL_USE)
        {
            active_betas.retain(|b| !b.eq_ignore_ascii_case(BETA_ADVANCED_TOOL_USE));
        }
        for beta in inline_betas {
            if rejected_betas.contains(&beta.to_ascii_lowercase())
                || active_betas.iter().any(|b| b.eq_ignore_ascii_case(beta))
            {
                continue;
            }
            let position = if beta == BETA_STRUCTURED_OUTPUTS {
                active_betas
                    .iter()
                    .position(|b| matches!(b.as_str(), BETA_DANGEROUS_TOOL_USE | BETA_TASK_BUDGETS))
            } else {
                None
            };
            active_betas.insert(position.unwrap_or(active_betas.len()), beta.to_owned());
        }
        let payload = CcNativeMessagesPayload {
            model: wire_model.clone(),
            messages,
            system: system_blocks,
            tools: tools_val,
            metadata: metadata_val,
            max_tokens,
            thinking: thinking_val,
            context_management: context_management_val,
            safeguards,
            output_config: output_config_val,
            speed,
            service_tier,
            thread,
            thread_id,
            diagnostics: diagnostics_val,
            fallbacks,
            fallback_credit_token,
            request_tags,
            mcp_servers,
            container,
            inference_geo,
            cache_control: top_level_cache_control,
            stream: stream_flag,
        };

        let tool_telemetry =
            collect_cc_tool_telemetry(draft, &session_uuid, is_crag_native_channel, &spec);
        let bearer = opts.bearer_token.as_deref().or_else(|| {
            draft
                .passthrough()
                .extra_fields
                .get("authorization")
                .and_then(Value::as_str)
        });
        let ordered_wire_headers = build_cc_2_1_337_wire_headers_full(
            &active_betas,
            &session_uuid,
            &prompt_uuid,
            &request_uuid,
            ctx.attempt,
            &tool_telemetry.prev_tool_durations,
            &tool_telemetry.cumulative_sandy_plover,
            bearer,
            entrypoint,
            &subagent_telemetry,
        );
        let header_map = wire_headers_to_headermap(&ordered_wire_headers)?;

        let endpoint_path = if is_count_tokens {
            CompactString::const_new(CC_COUNT_TOKENS_ENDPOINT_PATH)
        } else {
            CompactString::const_new(CC_MESSAGES_ENDPOINT_PATH)
        };
        let first_user_prefix_arg = pre_sampled_user_text
            .filter(|s| !s.is_empty())
            .or_else(|| (!fp3_source_text.is_empty()).then_some(fp3_source_text));
        let transport_envelope = Some(build_cc_transport_envelope(
            ctx,
            draft,
            prompt_mode,
            builtin_task_kind,
            opts,
            default_ttl,
            outbound_caller_cwd.as_deref(),
            &[],
            first_user_prefix_arg,
            tool_telemetry.is_tool_continuation,
            &ordered_wire_headers,
        ));

        Ok(OutboundRequest {
            payload,
            headers: header_map,
            endpoint_path,
            transport_envelope,
        })
    }
}

impl PlatformBuilder for CcNativeBuilder {
    type NativePayload = CcNativeMessagesPayload;

    fn builder_name(&self) -> &'static str {
        "cc_native_2_1_337"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        self.fill_with_options(draft, ctx, &CcNativeBuildOptions::default())
    }
}

#[cfg(test)]
mod tests;
