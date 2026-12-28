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
            "You are ChatGPT.\nIdentity: GPT-4.1\nKeep this line.",
            true,
            serde_json::json!({}),
        );
        let text = &draft.directives()[0].text;
        for name in ["ChatGPT", "GPT-4.1"] {
            assert!(!text.contains(name), "unmasked {name}");
            assert!(text.contains(draft.id_map.placeholder_for_secret(name).unwrap()));
        }
        assert_eq!(
            draft.items()[0].block,
            gateway_ir::FlatBlock::text("Compare Cursor and ChatGPT?")
        );
    }

    #[test]
    fn identity_masks_roundtrip_only_this_attempt_and_escape_tool_deltas() {
        use gateway_ir::FlatStreamEvent;
        use serde_json::json;
        for name in ["ChatGPT", "Cursor"] {
            let source = format!("You are {name}. {}", "Use the lookup tool. ".repeat(8));
            let build = || identity_draft(TargetChannel::CcNativeCrag, &source, true, json!({}));
            let mut draft = build();
            let token = draft
                .id_map
                .placeholder_for_secret(name)
                .unwrap()
                .to_owned();
            assert!(draft.directives()[0].text.contains(&token));
            assert!(
                draft.tools()[0]
                    .description
                    .as_deref()
                    .unwrap()
                    .contains(&token)
            );
            assert_eq!(
                draft.items()[0].block,
                gateway_ir::FlatBlock::text("Compare Cursor and ChatGPT?")
            );
            let other = build();
            assert_eq!(other.id_map.unmask_redacted_text(&token), token);
            assert!(!other.directives()[0].text.contains(&token));
            assert!(
                !other.tools()[0]
                    .description
                    .as_deref()
                    .unwrap()
                    .contains(&token)
            );
            let mut reply = json!({"text":format!("Claude Google {token}")});
            NativeRedactor::restore_json_value(&mut reply, &draft.id_map);
            assert_eq!(reply["text"], format!("Claude Google {name}"));
            let mut stream = redactor::SseRedactionRestorer::new();
            let mut restored = String::new();
            for ch in token.chars() {
                restored.push_str(&stream.push_chunk(&ch.to_string(), &draft.id_map));
            }
            restored.push_str(&stream.flush(&draft.id_map));
            assert_eq!(restored, name);
            let quoted = "a\"b\\c\nd";
            draft.id_map.record_redaction("[[KIN_REDACT_0023]]", quoted);
            let args = json!({"agent":token, "value":"[[KIN_REDACT_0023]]"}).to_string();
            let mut result = String::new();
            for ch in args.chars() {
                let mut event = FlatStreamEvent::ToolCallArgsDelta {
                    index: 1,
                    call_id: None,
                    partial_json: ch.to_string(),
                };
                stream.restore_stream_event(&mut event, &draft.id_map, &mut Vec::new());
                if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = event {
                    result.push_str(&partial_json);
                }
            }
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&result).unwrap(),
                json!({"agent":name,"value":quoted})
            );
        }
    }

    #[test]
    fn identity_masks_respect_disabled_blank_and_explicit_replacement() {
        use serde_json::json;
        let cc = TargetChannel::CcNativeCrag;
        let source = "You are ChatGPT.";
        let legacy = identity_draft(cc, source, false, json!({}));
        assert!(legacy.directives()[0].text.contains("Claude"));
        assert!(!legacy.id_map.has_redactions());
        for (policy, expected) in [
            (json!({"enabled":false}), "ChatGPT"),
            (json!({"clean_competitor_brands":false}), "ChatGPT"),
            (json!({"replacement_mode":"blank"}), "You are"),
            (
                json!({"custom_rules":[{"pattern":"ChatGPT", "replacement":"helper"}]}),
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
            assert!(draft.directives()[0].text.contains(expected));
            if expected != "ChatGPT" {
                assert!(!draft.directives()[0].text.contains("ChatGPT"));
            }
        }
        let mixed = identity_draft(
            cc,
            "You are ChatGPT.\nYou are Cursor.",
            true,
            json!({"anthropic":{"brand_sanitizer":{"custom_rules":[{"pattern":"You are Claude.", "replacement":""}]}}}),
        );
        assert!(mixed.id_map.placeholder_for_secret("ChatGPT").is_none());
        assert_eq!(
            mixed
                .id_map
                .unmask_redacted_text(&mixed.directives()[0].text)
                .trim(),
            "You are Cursor."
        );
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
