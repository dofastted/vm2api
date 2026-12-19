//! Gemini / CRAGGemini WAF v2 pre-sanitizer (`GeminiWafPreSanitizer`).
//!
//! Strictly enforces the C5 locked 6-stage canonical execution pipeline on per-attempt [`AttemptDraft`]:
//! - **Hard Exemption**: `ctx.is_exempt_api_direct()` immediately returns `Ok(())` without cloning
//!   or mutating any section of `AttemptDraft`.
//! - **Step A (Classify & `agy_cli` strip)**: captures `had_caller_leading_system` (excluding
//!   any operator `global_prompt`), detects compact-request exemptions, and strips official
//!   Antigravity/CLI `<identity>` headers BEFORE WAF alters identities.
//! - **Step B1 (Policy pre-WAF)**: runs `KeywordReplace` (`craggemini_system_prompt_rules`) and
//!   directive `replacement-rules` strictly on caller `Leading` directives, applies `StrictPure`
//!   strip, and inserts operator `global_prompt` as a distinctly tracked `Leading` directive.
//! - **Step C (Transport hygiene & DataURL image promotion)**: strips ANSI escapes and illegal
//!   `Cc` control chars; promotes validated `>= 8192B` `data:image/*;base64,...` inline URLs in
//!   `User` text items into `FlatBlock::Media` (up to 16 images / 15 MiB) and folds over-limit or
//!   non-user data URLs into safe text placeholders.
//! - **Step D (WAF 429 v2 three-track + Tools scrubbing)**: freezes KV-Cache prefix boundary at
//!   `first_assistant`, applies `Header` / `System` / `Anchored` + `Tools` tracks (and `All`-scoped
//!   `replacement-rules`), scrubs ALL `Leading` directives (`global_prompt` + caller system) with
//!   `deconflict_system_host_tags`, and guards Turn-1 user prose via `had_caller_leading_system`.
//! - **Step B2 (Place post-WAF)**: when effective placement is `UserAttachment` (and not compact
//!   exempt), drops empty post-WAF caller `Leading` directives, escapes inner
//!   `<system_prompt>` wrapper tags (configurable), checks the Turn-1 `190 KB` UTF-8 budget, and relocates
//!   caller system into a distinct Turn-1 `FlatItem` after leading `ToolResult` blocks.
//! - **Step E (Post-processing)**: runs AFTER `Place` to prune empty blocks with `AfterItem` index
//!   remapping, hoist `Thinking` blocks first within each `Assistant` turn, and resolve agy bridge
//!   `toolSummary` parameter collisions in `draft.id_map`.

use crate::{PlatformPreSanitizer, SanitizeError};
#[cfg(test)]
use compact_str::CompactString;
use gateway_ir::{AttemptDraft, DirectivePos, SlotContext, TargetChannel};
#[cfg(test)]
use gateway_ir::{
    DirectiveOrigin, FlatBlock, FlatItem, FlatMedia, FlatRole, MediaKind, MediaSource,
    OfficialHarnessKind, SystemDirective, ToolChoice,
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
use placement::{
    compute_pool_operator_directive_mask, is_attached_system_prompt_envelope,
    resolve_effective_placement,
};
#[cfg(test)]
use waf_v2::{clean_tool_output_billing_leaks, is_technical_cursor_term};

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

    /// Resolves effective policy by merging `self.config` with optional per-request
    /// `draft.passthrough().extra_fields["gemini_inbound_policy"]` (or `routing_config`).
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

    /// Step A (C5): Strip inbound official host/CLI prompts (Antigravity, Gemini CLI,
    /// and when WAF/strict_pure is active, Claude Code & Codex boilerplate) across
    /// `DirectivePos::Leading`, `DirectivePos::AfterItem`, and user `<system-reminder>` /
    /// context items BEFORE Step B placement/mode gates, while preserving concatenated custom text.
    ///
    /// Returns `true` ONLY for verified `ClientOrigin::AgyCli` requests (`skip_contents_system_waf`
    /// in Step D non-official `contents[]` WAF); NEVER bypasses Step B (`apply_step_b_with_config`)
    /// or conflates `agy_cli_strip` with `strict_pure` (#2989 / #3006).
    pub fn apply_agy_cli_strip(&self, draft: &mut AttemptDraft) -> bool {
        let cfg = self.resolve_effective_config(draft);
        agy_strip::apply_agy_cli_strip_with_config(draft, &cfg)
    }

    /// Step B (standalone): Apply `system`-scoped and `all`-scoped `replacement-rules` + inbound
    /// system policy & placement (`System` | `UserAttachment` `<system_prompt>` | `Strip`)
    /// + `global_prompt` directly for standalone callers outside [`Self::sanitize`].
    pub fn apply_inbound_system_placement(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<(), SanitizeError> {
        let cfg = self.resolve_effective_config(draft);
        placement::apply_step_b_with_config(draft, ctx, &cfg)
    }

    /// Step B.2 (C5): Standalone entry point for custom `replacement-rules` (kept for direct unit tests).
    pub fn apply_replacement_rules(
        &self,
        draft: &mut AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<(), SanitizeError> {
        let cfg = self.resolve_effective_config(draft);
        let compiled = placement::compile_replacement_rules(&cfg.replacement_rules)?;
        let op_mask = placement::compute_pool_operator_directive_mask(draft, ctx, &cfg);
        placement::apply_compiled_rules_to_directives(draft, &compiled, &op_mask)?;
        placement::apply_compiled_rules_to_body_and_tools(draft, &compiled)
    }

    /// Step C (C5): Strip ANSI escapes & illegal `Cc` control chars, and promote validated
    /// `>= 8192B` `data:image/*;base64,...` inline URLs in `User` text items to `FlatBlock::Media`.
    pub fn apply_transport_hygiene_and_data_urls(
        &self,
        draft: &mut AttemptDraft,
        min_b64_len: usize,
    ) {
        self.apply_transport_hygiene_and_data_urls_with_mode(
            draft,
            min_b64_len,
            DataUrlMode::Attach,
        );
    }

    fn apply_transport_hygiene_and_data_urls_with_mode(
        &self,
        draft: &mut AttemptDraft,
        min_b64_len: usize,
        data_url_mode: DataUrlMode,
    ) {
        transport::apply_transport_hygiene_and_data_urls_with_mode(
            draft,
            min_b64_len,
            data_url_mode,
        );
    }

    /// Step D (C5): Three-track WAF 429 v2 sanitization over `Leading` + `Anchored` + `Content` + `Tools`.
    pub fn apply_waf_v2_three_tracks(&self, draft: &mut AttemptDraft, ctx: &SlotContext) {
        let cfg = self.resolve_effective_config(draft);
        let had_leading = draft
            .directives()
            .iter()
            .any(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty());
        let _ = waf_v2::apply_waf_v2_internal(draft, ctx, &cfg, false, had_leading, None);
    }

    /// Step E (C5): Prune empty non-thinking text blocks, hoist `Thinking` blocks first per
    /// `Assistant` turn, and resolve agy bridge `toolSummary` parameter collisions in `draft.id_map`.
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
        draft.gateway_injected_system_texts.clear();
        // Hard exemption (#3026 / C4): Gemini API-Direct is 100% exempt from WAF v2 & placement.
        if ctx.is_exempt_api_direct() {
            return Ok(());
        }

        let is_google_ai_plan = ctx.channel == TargetChannel::GoogleAiPlan;
        let mut cfg = self.resolve_effective_config(draft);
        let pool_is_zero = draft
            .passthrough()
            .extra_fields
            .get("pool_prompt_mode")
            .and_then(Value::as_str)
            .is_some_and(|s| {
                matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "zero"
                        | "0"
                        | "replace"
                        | "zero-inject"
                        | "zero_inject"
                        | "0-inject"
                        | "0inject"
                )
            });
        let explicit_preset = ctx
            .persona_preset
            .as_deref()
            .or(cfg.persona_preset.as_deref());
        let is_zero_preset = !is_google_ai_plan
            && match explicit_preset {
                Some(raw) => matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "zero"
                        | "0"
                        | "replace"
                        | "zero-inject"
                        | "zero_inject"
                        | "0-inject"
                        | "0inject"
                ),
                None => pool_is_zero,
            };
        let user_waf_enabled = cfg.waf_enabled;
        if is_zero_preset {
            // Pure Google zero-injection: ALL system prompts (operator `global_prompt` + caller
            // system) go directly into the custom agent system prompt (`systemInstruction`),
            // bypassing inbound content policies (`strict_pure` / `keyword_replace`) and
            // `contents` placement while ALWAYS enforcing WAF third-party brand scrubbing.
            // Preserve non-identity image/DataURL behavior identically to `official_full`:
            // if the user disabled WAF, keep `data_url_mode = Keep` rather than silently enabling
            // DataURL folding/attaching.
            cfg.inbound_system_mode = InboundSystemMode::Default;
            cfg.system_placement = SystemPlacementMode::System;
            cfg.waf_enabled = true;
            cfg.rewrite_agent_guidelines = true;
            if !user_waf_enabled {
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
            // Google AI Plan Interactions API carries `system_instruction` natively, preserves
            // `thought.signature` / `thoughtSignature`, and enforces a 64B wire tool-name ceiling.
            cfg.preserve_thought_signatures = true;
            cfg.system_placement = SystemPlacementMode::System;
            cfg.escape_slashes = SlashEscapeMode::None;
        }
        draft.preserve_thinking_signatures = cfg.preserve_thought_signatures;
        if !cfg.preserve_thought_signatures {
            post::strip_gemini_thought_signatures(draft);
        }

        // Step A (Classify): capture compact exemption, `had_caller_leading_system` (excluding any
        // pre-existing operator `global_prompt`), and detect/strip official `agy_cli` / harness
        // prompts BEFORE Policy/WAF mutates identities.
        let is_compact_exempt = placement::is_gemini_compact_exempt(draft);
        let existing_gp = placement::detach_existing_global_prompt(draft, ctx, &cfg);
        // A first caller directive equal to the configured prompt is reused for idempotence.
        // Remember that collision before the WAF can change its spelling.
        let reused_caller = existing_gp.as_ref().is_some_and(|gp| {
            draft
                .shared_base()
                .directives
                .iter()
                .any(|dir| dir.text.trim() == gp.text.trim())
        });
        let had_caller_leading_system =
            placement::has_caller_leading_system_before_policy(draft, ctx, &cfg);
        let skip_contents_system_waf = agy_strip::apply_agy_cli_strip_with_config(draft, &cfg);
        let official_agy_passthrough =
            ctx.official_passthrough && draft.facts().client_origin.is_agy_cli();

        // Step B1 (Policy pre-WAF): apply KeywordReplace + directive replacement-rules ONLY to
        // caller directives, apply StrictPure strip, and insert operator `global_prompt` as a
        // distinctly tracked `Leading` directive alongside pool `override` / `append` prompts.
        let compiled_rules = placement::compile_replacement_rules(&cfg.replacement_rules)?;
        let mut is_operator_leading = placement::apply_step_b1_policy_with_compiled(
            draft,
            ctx,
            &cfg,
            &compiled_rules,
            existing_gp,
        )?;

        // Step C (Hygiene): transport char strip & `>= 8192B` DataURL image promotion.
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

        // Apply `All`-scoped legacy replacement-rules to items & tools after DataURL promotion and
        // before WAF v2 identity scrubbing (so rewritten brand strings are still neutralized).
        if compiled_rules
            .iter()
            .any(|r| r.scope == ReplacementScope::All)
        {
            placement::apply_compiled_rules_to_body_and_tools(draft, &compiled_rules)?;
        }

        // Step D (WAF v2): three-track sanitization (`Header` / `System` / `Anchored` + `Tools`),
        // scrubbing ALL `Leading` directives (`global_prompt` + caller system) with
        // `deconflict_system_host_tags` and guarding Turn-1 user prose via `had_caller_leading_system`.
        // Bypassed for verified official `agycli` passthrough traffic (`official_passthrough=true`)
        // so user text & tool descriptions are not mangled by third-party WAF rules while Step A/C/E/F
        // still enforce official tag/envelope stripping and wire hygiene.
        if !official_agy_passthrough {
            waf_v2::apply_waf_v2_internal(
                draft,
                ctx,
                &cfg,
                skip_contents_system_waf,
                had_caller_leading_system,
                Some(&mut is_operator_leading),
            )?;
        }

        // Placement moves caller directives into contents, invalidating the parallel origin mask.
        if !official_agy_passthrough {
            let directives = draft.directives().iter().zip(&is_operator_leading);
            draft.gateway_injected_system_texts = directives
                .clone()
                .skip(usize::from(reused_caller))
                .filter(|(dir, operator)| **operator && dir.position == DirectivePos::Leading)
                .map(|(dir, _)| dir.text.trim())
                .filter(|text| !text.is_empty())
                // Different caller and operator strings can become identical after scrubbing.
                .filter(|text| {
                    !directives
                        .clone()
                        .any(|(dir, operator)| !operator && dir.text.contains(*text))
                })
                .map(str::to_owned)
                .collect();
        }

        // Step B2 (Place post-WAF): relocate post-WAF caller leading directives into Turn-1
        // `<system_prompt>` when `effective_placement == UserAttachment`, respecting
        // compact exemption, empty-directive elimination, inner-tag escaping, 190 KB budget
        // fallback, and leading `ToolResult` anchor order.
        placement::apply_step_b2_place(draft, &cfg, is_compact_exempt, &is_operator_leading);

        // Post-WAF ACP slash escaping (`U+200B` zero-width separator before `/`, default off when
        // `supports_clean_acp_text` / `escape_slash_in_acp == false`, aligned with `postProcessCragContents`).
        if cfg.escape_slashes != SlashEscapeMode::None {
            placement::apply_slash_escaping(draft, cfg.escape_slashes);
        }

        // Step E (Post): empty block pruning, `Thinking` hoist-first, & wire tool-name bridging
        // AFTER `Place` so `AfterItem(idx)` indices remain exact!
        let max_wire_tool_len = if is_google_ai_plan {
            gateway_proto::wire::gemini::MAX_DIRECT_GEMINI_WIRE_TOOL_NAME_LEN
        } else {
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN
        };
        post::apply_post_processing_with_config(draft, &cfg, max_wire_tool_len);

        // Step F (Session-switch purification, aligned with Node `resetInboundRequestFeaturesForFailover`):
        // When switching Google accounts or running on a post-switch purified session, strip stale
        // caller correlation/cache fields and apply deterministic per-account Feistel tool-ID mapping
        // for explicit non-synthetic tool IDs (`draft.id_map.set_tool_id_seed` enables symmetric restore).
        if ctx.slot_switched || ctx.session_purified {
            post::purify_gemini_session_for_slot(draft, ctx);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
