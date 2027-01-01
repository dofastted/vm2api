use crate::{PlatformPreSanitizer, SanitizeError};
#[cfg(test)]
use compact_str::CompactString;
use gateway_ir::{AttemptDraft, SlotContext, TargetChannel};
#[cfg(test)]
use gateway_ir::{
    DirectiveOrigin, DirectivePos, FlatBlock, FlatItem, FlatMedia, FlatRole, MediaKind,
    MediaSource, OfficialHarnessKind, SystemDirective, ToolChoice,
};
use serde_json::Value;

mod agy_strip;
mod config;
mod placement;
mod post;
mod transport;
mod waf_v2;

pub use config::{
    CUSTOM_AGENT_DEFAULT, CtfPolicyStripMode, DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES,
    DEFAULT_SYSTEM_PROMPT_TAG, DEFAULT_TEXT_DATA_URL_MIN_BYTES, DataUrlMode,
    GEMINI_ANTIGRAVITY_CLI_IDENTITY, GEMINI_ANTIGRAVITY_HARNESS_IDENTITY, GEMINI_NEUTRAL_IDENTITY,
    GeminiWafConfig, InboundSystemMode, InboundSystemPromptRule, LEGACY_SYSTEM_PROMPT_TAG,
    MAX_GLOBAL_SYSTEM_PROMPT_CHARS, MAX_INBOUND_SYSTEM_PROMPT_BYTES,
    MAX_INBOUND_SYSTEM_RULE_MATCHES, MAX_REPLACEMENT_OUTPUT_BYTES, MAX_REPLACEMENT_RULES,
    MAX_TEXT_DATA_URL_ATTACHED_BYTES, MAX_TEXT_DATA_URL_ATTACHMENTS, PI_CODEMODE_SCAN_MAX_CHARS,
    PromptNormalizationMode, RESERVED_SYSTEM_PROMPT_TAGS, ReplacementMatchMode, ReplacementRule,
    ReplacementScope, RuleAction, SlashEscapeMode, SystemPlacementMode, WafCustomRule,
    WafCustomRuleScope, custom_agent_profile_problem, is_valid_custom_agent_profile,
    normalize_custom_agent_profile, normalize_system_prompt_tag,
};
pub use placement::validate_re2_safe_pattern;
pub use post::register_gemini_wire_tool_names;

#[cfg(test)]
use placement::{is_attached_system_prompt_envelope, resolve_effective_placement};
#[cfg(test)]
use waf_v2::{clean_tool_output_billing_leaks, is_technical_cursor_term};

pub(super) fn is_zero_preset_str(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "zero" | "0" | "replace" | "zero-inject" | "zero_inject" | "0-inject" | "0inject"
    )
}

/// Precedence: `ctx.persona_preset` > explicit `pool_prompt_mode` > `cfg.persona_preset`.
pub(super) fn resolve_effective_is_zero_preset(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> bool {
    if ctx.channel == TargetChannel::GoogleAiPlan {
        return false;
    }
    if let Some(raw) = ctx
        .persona_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return is_zero_preset_str(raw);
    }
    if let Some(pool_mode) = draft
        .passthrough()
        .extra_fields
        .get("pool_prompt_mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
    {
        if is_zero_preset_str(&pool_mode) {
            return true;
        }
        if matches!(pool_mode.as_str(), "official" | "official_full") {
            return false;
        }
    }
    cfg.persona_preset
        .as_deref()
        .is_some_and(is_zero_preset_str)
}

#[derive(Clone, Debug, Default)]
pub struct GeminiWafPreSanitizer {
    config: GeminiWafConfig,
}

impl GeminiWafPreSanitizer {
    pub fn new(config: GeminiWafConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &GeminiWafConfig {
        &self.config
    }

    fn resolve_effective_config(&self, draft: &AttemptDraft) -> GeminiWafConfig {
        let extra = &draft.passthrough().extra_fields;
        let mut cfg = self.config.clone();
        if let Some(routing_val) = extra.get("gemini_routing_config") {
            let root = routing_val
                .get("routing")
                .filter(|v| v.is_object())
                .unwrap_or(routing_val);
            if let Some(obj) = root.as_object() {
                cfg.apply_policy_object(obj);
            }
        }
        if let Some(policy_val) = extra.get("gemini_inbound_policy") {
            let root = policy_val
                .get("routing")
                .filter(|v| v.is_object())
                .unwrap_or(policy_val);
            if let Some(obj) = root.as_object() {
                cfg.apply_policy_object(obj);
            }
        }
        cfg
    }

    #[cfg(test)]
    pub fn apply_agy_cli_strip(&self, draft: &mut AttemptDraft) -> bool {
        let cfg = self.resolve_effective_config(draft);
        agy_strip::apply_agy_cli_strip_with_config(draft, &cfg, TargetChannel::GeminiCrag)
    }

    #[cfg(test)]
    pub fn apply_inbound_system_placement(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<(), SanitizeError> {
        let cfg = self.resolve_effective_config(draft);
        placement::apply_step_b_with_config(draft, ctx, &cfg)
    }

    #[cfg(test)]
    pub fn apply_waf_v2_three_tracks(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        let cfg = self.resolve_effective_config(draft);
        let had_leading = draft
            .directives()
            .iter()
            .any(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty());
        let _ = waf_v2::apply_waf_v2_internal(draft, ctx, &cfg, false, had_leading, None);
    }

    #[cfg(test)]
    pub fn apply_post_processing(&self, draft: &mut AttemptDraft) {
        post::apply_post_processing_with_config(
            draft,
            &self.config,
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
        );
    }
}

impl PlatformPreSanitizer for GeminiWafPreSanitizer {
    fn sanitizer_name(&self) -> &'static str {
        "gemini_waf_pre_sanitizer"
    }

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError> {
        if ctx.is_exempt_api_direct() {
            draft.gateway_injected_system_indices.clear();
            return Ok(());
        }

        let is_google_ai_plan = ctx.channel == TargetChannel::GoogleAiPlan;
        let mut cfg = self.resolve_effective_config(draft);
        let is_zero_preset = resolve_effective_is_zero_preset(draft, ctx, &cfg);
        let user_waf_enabled = cfg.waf_enabled;
        if is_zero_preset {
            // Zero-injection keeps all system prompts in systemInstruction while still enforcing mandatory brand scrubbing.
            cfg.inbound_system_mode = InboundSystemMode::Default;
            cfg.system_placement = SystemPlacementMode::System;
            // When user disabled WAF, turn on only mandatory identity scrubbing without enabling optional rewrites or DataURL folding.
            if !user_waf_enabled {
                cfg.waf_enabled = true;
                cfg.rewrite_agent_guidelines = false;
                cfg.rewrite_codemode = false;
                cfg.strip_billing_headers = false;
                cfg.strip_ctf_policy = CtfPolicyStripMode::Off;
                cfg.waf_custom_rules.clear();
                cfg.data_url_mode = DataUrlMode::Keep;
            }
            if cfg.prompt_normalization == PromptNormalizationMode::Off {
                cfg.prompt_normalization = PromptNormalizationMode::Auto;
            }
            let supports_acp_custom_agent =
                cfg.acp_custom_agent_v1 || agy_strip::draft_supports_acp_custom_agent_v1(draft);
            if supports_acp_custom_agent {
                let profile = normalize_custom_agent_profile(&cfg.custom_agent_profile);
                draft
                    .passthrough_mut()
                    .extra_fields
                    .insert("custom_agent_profile".to_owned(), Value::String(profile));
            }
        }
        if is_google_ai_plan {
            cfg.preserve_thought_signatures = true;
            cfg.system_placement = SystemPlacementMode::System;
            cfg.escape_slashes = SlashEscapeMode::None;
        }
        draft.preserve_thinking_signatures = cfg.preserve_thought_signatures;
        if !cfg.preserve_thought_signatures {
            post::strip_gemini_thought_signatures(draft);
        }

        // Classify and strip official host prompts before Policy/WAF mutates identities.
        let is_compact_exempt = placement::is_gemini_compact_exempt(draft);
        let existing_gp = placement::detach_existing_global_prompt(draft, ctx, &cfg);
        let had_caller_leading_system =
            placement::has_caller_leading_system_before_policy(draft, &cfg);
        let is_official_agy = agy_strip::apply_agy_cli_strip_with_config(draft, &cfg, ctx.channel);
        let official_agy_passthrough = ctx.official_passthrough && is_official_agy;

        let compiled_rules = placement::compile_replacement_rules(&cfg.replacement_rules)?;
        let mut is_operator_leading = placement::apply_step_b1_policy_with_compiled(
            draft,
            &cfg,
            &compiled_rules,
            existing_gp,
        )?;

        let effective_data_url_mode = if cfg.waf_enabled {
            cfg.data_url_mode
        } else {
            DataUrlMode::Keep
        };
        transport::apply_transport_hygiene_and_data_urls_with_mode(
            draft,
            cfg.min_data_url_bytes,
            effective_data_url_mode,
        );

        // Run All-scoped replacement rules before WAF so rewritten brand strings are still neutralized.
        if compiled_rules
            .iter()
            .any(|r| r.scope == ReplacementScope::All)
        {
            placement::apply_compiled_rules_to_body_and_tools(draft, &compiled_rules)?;
        }

        // Official agycli passthrough skips brand WAF, but keeps Step B1 directive provenance for payload audit.
        if !official_agy_passthrough {
            waf_v2::apply_waf_v2_internal(
                draft,
                ctx,
                &cfg,
                false,
                had_caller_leading_system,
                Some(&mut is_operator_leading),
            )?;
        }

        placement::apply_step_b2_place(draft, &cfg, is_compact_exempt, &is_operator_leading);

        if ctx.home_path_unify && ctx.channel == TargetChannel::GeminiCrag {
            crate::home_path_unify::apply_home_path_unification(draft, ctx);
            if draft.facts().inbound_proto == gateway_ir::WireProtocol::Anthropic {
                crate::anthropic::record_project_slug_prefixes(draft);
            }
        }

        if cfg.escape_slashes != SlashEscapeMode::None {
            placement::apply_slash_escaping(draft, cfg.escape_slashes);
        }

        // Run Step E after Place so `AfterItem(idx)` remapping stays exact.
        let max_wire_tool_len = if is_google_ai_plan {
            gateway_proto::wire::gemini::MAX_DIRECT_GEMINI_WIRE_TOOL_NAME_LEN
        } else {
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN
        };
        post::apply_post_processing_with_config(draft, &cfg, max_wire_tool_len);

        if ctx.slot_switched || ctx.session_purified {
            post::purify_gemini_session_for_slot(draft, ctx);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
