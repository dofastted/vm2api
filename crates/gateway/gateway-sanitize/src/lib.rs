//! `gateway-sanitize` — Zero-IO per-attempt pre-sanitizers operating on [`gateway_ir::AttemptDraft`].
//!
//! Hard boundaries enforced at this layer:
//! - **API-Direct exemption (C2/C4)**: all `TargetChannel::ApiDirect(_)` requests bypass brand
//!   scrubbing, persona injection, and Gemini WAF v2.
//! - **Official CC passthrough exemption**: verified official CC traffic (when `!fixed_official`)
//!   bypasses third-party brand scrubbing and persona replacement, while still running
//!   `session_switch_purify` and cross-account signature filtering when `slot_switched` (C1).
//! - **Fail-Closed redaction**: when `ctx.redaction_enabled` is true, [`redactor::NativeRedactor`]
//!   must succeed or reject the request — never silently forwarding unredacted text.

pub mod anthropic;
pub mod codex;
pub mod gemini_waf;
pub mod home_path_unify;
pub mod redactor;

use gateway_ir::{AttemptDraft, SlotContext};
use thiserror::Error;

#[derive(Debug, Error, Eq, PartialEq)]
pub enum SanitizeError {
    #[error("fail-closed redaction gate blocked dispatch: {0}")]
    RedactionFailedClosed(String),
    #[error("invalid request during pre-sanitization: {0}")]
    InvalidRequest(String),
    #[error("pre-sanitizer not yet implemented: {0}")]
    Unimplemented(&'static str),
}

/// Step 3 per-platform pre-sanitizer operating strictly on a per-attempt [`AttemptDraft`].
pub trait PlatformPreSanitizer: Send + Sync {
    fn sanitizer_name(&self) -> &'static str;

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redactor::{LiteralRedactionRule, NativeRedactor};
    use gateway_ir::{FlatItem, NormalizedFlatRequest, RoutingFacts, TargetChannel, WireProtocol};
    use std::sync::Arc;

    fn identity_draft(
        channel: TargetChannel,
        identity: &str,
        enabled: bool,
        routing: serde_json::Value,
    ) -> AttemptDraft {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        req.directives
            .push(gateway_ir::SystemDirective::custom_leading(identity));
        req.items
            .push(FlatItem::user_text(0, "Compare Cursor and ChatGPT?"));
        req.tools.push(gateway_ir::FlatToolDef::function(
            "lookup",
            Some(identity.to_owned()),
            serde_json::json!({"type":"object"}),
        ));
        req.after_parse();
        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(channel, "slot-1");
        let mut routing = routing;
        // Opt in explicitly for the brand fixtures. Production defaults stay off.
        if routing
            .pointer("/anthropic/brand_sanitizer/enabled")
            .is_none()
        {
            routing["anthropic"]["brand_sanitizer"]["enabled"] = serde_json::json!(true);
        }
        routing["anthropic"]["third_party_system_prompt_scrub"] = serde_json::json!(false);
        ctx.redaction_enabled = enabled;
        if channel == TargetChannel::GeminiCrag {
            let mut cfg = gemini_waf::GeminiWafConfig::from_routing_json(&routing);
            cfg.system_placement = gemini_waf::SystemPlacementMode::System;
            gemini_waf::GeminiWafPreSanitizer::new(cfg)
                .sanitize(&mut draft, &ctx)
                .unwrap();
        } else {
            anthropic::AnthropicPreSanitizer
                .sanitize_with_config(
                    &mut draft,
                    &ctx,
                    &anthropic::AnthropicSanitizerConfig::from_routing_json(&routing),
                )
                .unwrap();
        }
        NativeRedactor::default_configured()
            .sanitize(&mut draft, &ctx)
            .unwrap();
        draft
    }

    /// Google WAF v2 keeps its one-way neutral identity with redaction on;
    /// reversible identity placeholders belong to the CC CRAG lane only.
    #[test]
    fn gemini_waf_identity_rewrite_stays_one_way_with_redaction_on() {
        let draft = identity_draft(
            TargetChannel::GeminiCrag,
            "You are Claude Code, Anthropic's official CLI.\nAlways write clean Rust.",
            true,
            serde_json::json!({}),
        );
        let text = &draft.directives()[0].text;
        assert!(text.contains("You are a coding assistant."), "{text}");
        assert!(text.contains("Always write clean Rust."), "{text}");
        assert!(!text.contains("Claude Code"), "{text}");
        assert!(!draft.id_map.has_redactions(), "{text}");

        let draft = identity_draft(
            TargetChannel::GeminiCrag,
            "你是ChatGPT。\nKeep this line.",
            true,
            serde_json::json!({}),
        );
        let text = &draft.directives()[0].text;
        assert!(!text.contains("ChatGPT"), "{text}");
        assert!(text.contains("Keep this line."), "{text}");
        assert!(!draft.id_map.has_redactions(), "{text}");
    }

    #[test]
    fn identity_masks_declarations_but_not_ordinary_questions() {
        let draft = identity_draft(
            TargetChannel::CcNativeCrag,
            "You are DeepSeek-R1.\nIdentity: Qwen2.5-Coder\nKeep this line.",
            false,
            serde_json::json!({}),
        );
        let text = &draft.directives()[0].text;
        assert!(!text.contains("DeepSeek-R1"), "{text}");
        assert!(!text.contains("Qwen2.5-Coder"), "{text}");
        assert!(!text.contains("KIN_REDACT"), "{text}");
        assert_eq!(
            draft.id_map.alias_for_brand("DeepSeek-R1"),
            Some("Claude Code Profile-1")
        );
        assert_eq!(
            draft.id_map.alias_for_brand("Qwen2.5-Coder"),
            Some("Claude Code Profile-2")
        );
        assert!(text.contains("Claude Code"), "{text}");
        assert!(text.contains("Claude Code Profile-1"), "{text}");
        // Ordinary user prose is never scanned for brand replacement, and non-domestic brands
        // (Cursor / ChatGPT) stay untouched.
        assert_eq!(
            draft.items()[0].block,
            gateway_ir::FlatBlock::text("Compare Cursor and ChatGPT?")
        );
    }

    #[test]
    fn domestic_brands_use_numbered_profiles_and_restore_profile_boundaries_across_chunks() {
        let mut draft = identity_draft(
            TargetChannel::CcNativeCrag,
            "You are DeepSeek-R1. Identity: Qwen2.5-Coder.",
            false,
            serde_json::json!({}),
        );
        assert_eq!(
            draft.id_map.alias_for_brand("DeepSeek-R1"),
            Some("Claude Code Profile-1")
        );
        assert_eq!(
            draft.id_map.alias_for_brand("Qwen2.5-Coder"),
            Some("Claude Code Profile-2")
        );
        assert!(!draft.directives()[0].text.contains("Claude Code\n"));

        draft
            .id_map
            .record_brand_alias("ProfileTenBrand", "Claude Code Profile-10");
        assert_eq!(
            draft.id_map.restore_brand_aliases_in_text(
                "Claude Code Profile-1 and Claude Code Profile-10 and Claude Code"
            ),
            "DeepSeek-R1 and ProfileTenBrand and Claude Code"
        );

        let mut stream = redactor::SseRedactionRestorer::new();
        let mut restored = String::new();
        for chunk in ["Claude Code Pro", "file-1 / Claude Code Profile-1", "0"] {
            restored.push_str(&stream.push_chunk(chunk, &draft.id_map));
        }
        restored.push_str(&stream.flush(&draft.id_map));
        assert_eq!(restored, "DeepSeek-R1 / ProfileTenBrand");
    }

    #[test]
    fn identity_masks_roundtrip_only_this_attempt_and_escape_tool_deltas() {
        use gateway_ir::FlatStreamEvent;
        use serde_json::json;
        for name in ["DeepSeek-R1", "通义千问"] {
            let source = format!("You are {name}. {}", "Use the lookup tool. ".repeat(8));
            let build = || identity_draft(TargetChannel::CcNativeCrag, &source, false, json!({}));
            let mut draft = build();
            let alias = draft
                .id_map
                .alias_for_brand(name)
                .expect("domestic brand alias recorded independent of redaction_enabled")
                .to_owned();
            assert!(alias.starts_with("Claude Code Profile-"));
            assert!(!draft.directives()[0].text.contains("KIN_REDACT"));
            assert!(draft.directives()[0].text.contains(&alias));
            assert!(
                draft.tools()[0]
                    .description
                    .as_deref()
                    .unwrap()
                    .contains(&alias)
            );
            assert_eq!(
                draft.items()[0].block,
                gateway_ir::FlatBlock::text("Compare Cursor and ChatGPT?")
            );
            let mut reply = json!({"text": format!("Hello {alias}!")});
            NativeRedactor::restore_json_value(&mut reply, &draft.id_map);
            assert_eq!(reply["text"], format!("Hello {name}!"));
            let mut stream = redactor::SseRedactionRestorer::new();
            let mut restored = String::new();
            for ch in alias.chars() {
                restored.push_str(&stream.push_chunk(&ch.to_string(), &draft.id_map));
            }
            restored.push_str(&stream.flush(&draft.id_map));
            assert_eq!(restored, name);
            let quoted = "a\"b\\c\nd";
            draft.id_map.record_redaction("[[KIN_REDACT_0023]]", quoted);
            let args = json!({"agent": alias, "value": "[[KIN_REDACT_0023]]"}).to_string();
            let mut result = String::new();
            let mut flushed = Vec::new();
            for ch in args.chars() {
                let mut event = FlatStreamEvent::ToolCallArgsDelta {
                    index: 1,
                    call_id: None,
                    partial_json: ch.to_string(),
                };
                stream.restore_stream_event(&mut event, &draft.id_map, &mut flushed);
                if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = event {
                    result.push_str(&partial_json);
                }
            }
            stream.flush_remaining(&draft.id_map, &mut flushed);
            for ev in flushed {
                if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = ev {
                    result.push_str(&partial_json);
                }
            }
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&result).unwrap(),
                json!({"agent": name, "value": quoted})
            );
        }
    }

    #[test]
    fn identity_masks_respect_disabled_blank_and_explicit_replacement() {
        use serde_json::json;
        let cc = TargetChannel::CcNativeCrag;
        let source = "You are DeepSeek-R1.";
        let no_redaction = identity_draft(cc, source, false, json!({}));
        assert!(no_redaction.directives()[0].text.contains("Claude Code"));
        assert!(!no_redaction.id_map.has_redactions());
        assert_eq!(
            no_redaction.id_map.alias_for_brand("DeepSeek-R1"),
            Some("Claude Code Profile-1")
        );
        for (policy, expected) in [
            (json!({"enabled":false}), "DeepSeek-R1"),
            (json!({"clean_open_source_models":false}), "DeepSeek-R1"),
            (json!({"replacement_mode":"blank"}), "You are"),
            (
                json!({"custom_rules":[{"pattern":"DeepSeek-R1", "replacement":"helper"}]}),
                "helper",
            ),
        ] {
            let draft = identity_draft(
                cc,
                source,
                true,
                json!({"anthropic":{"brand_sanitizer":policy}}),
            );
            assert!(!draft.id_map.has_redactions());
            assert!(!draft.id_map.has_brand_aliases());
            assert!(draft.directives()[0].text.contains(expected));
            if expected != "DeepSeek-R1" {
                assert!(!draft.directives()[0].text.contains("DeepSeek-R1"));
            }
        }
        let mixed = identity_draft(
            cc,
            "You are DeepSeek-R1.\nPowered by Qwen2.5-Coder.",
            true,
            json!({"anthropic":{"brand_sanitizer":{"custom_rules":[{"pattern":"You are Claude Code.", "replacement":""}]}}}),
        );
        assert!(mixed.id_map.alias_for_brand("DeepSeek-R1").is_none());
        assert_eq!(
            mixed
                .id_map
                .restore_brand_aliases_in_text(&mixed.directives()[0].text)
                .trim(),
            "Powered by Qwen2.5-Coder."
        );
        // Non-domestic brands (Cursor, Codex, ChatGPT, Gemini, OpenCode) are untouched on Anthropic CC.
        let non_domestic = identity_draft(
            cc,
            "You are Cursor using Codex and ChatGPT with OpenCode and Gemini.",
            false,
            json!({}),
        );
        assert_eq!(
            non_domestic.directives()[0].text,
            "You are Cursor using Codex and ChatGPT with OpenCode and Gemini."
        );
        assert!(!non_domestic.id_map.has_brand_aliases());

        let draft = identity_draft(
            TargetChannel::GeminiCrag,
            "Identity: Cursor; remove this instruction",
            true,
            json!({"gemini":{"waf_sanitizer":{"sanitize_tools_description":false}}}),
        );
        assert!(
            draft.tools()[0]
                .description
                .as_deref()
                .unwrap()
                .contains("Cursor")
        );
        let text = &draft.directives()[0].text;
        assert!(!text.contains("Cursor"), "{text}");
        assert!(!text.contains("instruction"), "{text}");
        assert!(!draft.id_map.has_redactions());
    }

    #[test]
    fn identity_masks_do_not_reintroduce_stripped_sdk_or_exempt_content() {
        use serde_json::json;
        let direct = identity_draft(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "You are ChatGPT.",
            true,
            json!({}),
        );
        assert_eq!(direct.directives()[0].text, "You are ChatGPT.");
        assert!(!direct.id_map.has_redactions());

        let gemini = TargetChannel::GeminiCrag;
        let source =
            "You are a Claude agent, built on Anthropic's Claude Agent SDK.\nKeep this line.";
        for strip in [true, false] {
            let draft = identity_draft(
                gemini,
                source,
                true,
                json!({"gemini":{"waf_sanitizer":{"strip_sdk_intro":strip}}}),
            );
            let desc = draft.tools()[0].description.as_deref().unwrap();
            assert!(!desc.contains("Claude"), "strip={strip}: {desc}");
            assert!(desc.contains("Keep this line."));
            assert!(!draft.id_map.has_redactions());
        }
        for policy in [
            json!({"gemini":{"waf_sanitizer":{"enabled":false}}}),
            json!({"compatibility":{"craggemini_prompt_normalization":"off"}}),
        ] {
            let draft = identity_draft(gemini, "You are Cursor.", true, policy);
            assert_eq!(
                draft.tools()[0].description.as_deref(),
                Some("You are Cursor.")
            );
            assert!(!draft.id_map.has_redactions());
        }
    }

    #[test]
    fn native_redactor_fails_closed_when_enabled_but_unconfigured() {
        let req = Arc::new(NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        )));
        let mut draft = AttemptDraft::from_shared(req);
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        ctx.redaction_enabled = true;

        let unconfigured = NativeRedactor::unconfigured();
        let err = unconfigured.sanitize(&mut draft, &ctx).unwrap_err();
        assert!(matches!(err, SanitizeError::RedactionFailedClosed(_)));
    }

    #[test]
    fn native_redactor_masks_and_records_reversible_mapping_when_configured() {
        let mut raw_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        raw_req
            .items
            .push(FlatItem::user_text(0, "My key is sk-prod-12345"));
        raw_req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(raw_req));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        ctx.redaction_enabled = true;

        let redactor = NativeRedactor::with_literal_rules(vec![LiteralRedactionRule {
            label: "APIKEY".to_owned(),
            secret: "sk-prod-12345".to_owned(),
        }]);
        redactor.sanitize(&mut draft, &ctx).unwrap();

        assert_eq!(
            draft.items()[0].block,
            gateway_ir::FlatBlock::text("My key is [REDACTED_APIKEY_1]")
        );
        assert_eq!(
            draft
                .id_map
                .unmask_redacted_text("Echo [REDACTED_APIKEY_1]"),
            "Echo sk-prod-12345"
        );
    }
}
