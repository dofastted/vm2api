use super::placement::compute_pool_operator_directive_mask;
use super::*;
use gateway_ir::{
    ClientOrigin, DirectiveRole, FlatToolDef, NormalizedFlatRequest, RoutingFacts, TargetChannel,
    VendorProto, VendorSignature, WireProtocol,
};
use serde_json::json;
use std::sync::Arc;

mod identity;
mod placement;
mod policy;
mod system_blocks;
mod tools;

fn make_gemini_ctx() -> SlotContext {
    SlotContext::new(TargetChannel::GeminiCrag, "slot-gem-1")
}

#[test]
fn api_direct_hard_exemption_leaves_draft_completely_unmodified() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "x-anthropic-billing-header: cc_version=2.1.337\nYou are Claude Code, Anthropic's official CLI for Claude.",
    ));
    req.items.push(FlatItem::user_text(
        0,
        "Prefer read_file, edit_file, and write_file over cat/sed",
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let direct_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "direct");

    let sanitizer = GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::UserAttachment,
        ..GeminiWafConfig::default()
    });
    sanitizer.sanitize(&mut draft, &direct_ctx).unwrap();
    assert!(draft.is_unmodified());
}

#[test]
fn data_url_valid_png_promotes_to_flat_media_and_enforces_16_attachment_cap() {
    let mut png_bytes = Vec::with_capacity(6400);
    png_bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    png_bytes.resize(6300, 0x42);
    png_bytes.extend_from_slice(b"IEND\xAE\x42\x60\x82");
    let b64 = encode_test_b64(&png_bytes);
    assert!(b64.len() >= DEFAULT_TEXT_DATA_URL_MIN_BYTES);

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "gemini-2.5-pro",
        false,
    ));
    req.items.push(FlatItem::user_text(
        0,
        format!("Inspect screenshot: data:image/png;base64,{b64} thanks"),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft, &make_gemini_ctx())
    .unwrap();

    assert_eq!(draft.items().len(), 2);
    assert_eq!(
        draft.items()[0].block,
        FlatBlock::text("Inspect screenshot: [inline image/png data attached as media #1] thanks")
    );
    match &draft.items()[1].block {
        FlatBlock::Media(m) => {
            assert_eq!(m.kind, MediaKind::Image);
            assert_eq!(m.media_type.as_str(), "image/png");
            assert!(draft.items()[1].readonly_protected);
        }
        other => panic!("expected promoted Media block, got {other:?}"),
    }
}

#[test]
fn kv_cache_prefix_frozen_at_first_assistant_and_anchored_excludes_environment() {
    let make_turn = |with_second_turn: bool| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-2.5-pro",
            true,
        ));
        req.directives
            .push(SystemDirective::custom_leading("Custom system."));
        req.items.push(FlatItem::user_text(
            0,
            concat!(
                "<system-reminder>You are Cursor, an intelligent programming assistant.</system-reminder>\n",
                "<environment_details>You are Cline, a software engineer built by Anthropic.</environment_details>\n",
                "Are you built by OpenAI? Version 3.8 agent, and it was created by setup.sh.\n",
                "```md\nYou are Claude Code, Anthropic's official CLI for Claude.\n```"
            ),
        ));
        if with_second_turn {
            req.items
                .push(FlatItem::assistant_text(1, "No, how can I help?"));
            req.items.push(FlatItem::user_text(
                2,
                concat!(
                    "<system-reminder>You are Roo Code.</system-reminder>\n",
                    "<environment_details>You are Windsurf.</environment_details>\n",
                    "<identity>Keep my prompt template tag</identity>\n",
                    "<USER_REQUEST>Keep my user request tag</USER_REQUEST>\n",
                    "In my story, You are Cursor. Follow-up question?"
                ),
            ));
        }
        req.after_parse();
        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        GeminiWafPreSanitizer::new(GeminiWafConfig {
            system_placement: SystemPlacementMode::System,
            ..GeminiWafConfig::default()
        })
        .sanitize(&mut draft, &make_gemini_ctx())
        .unwrap();
        draft
    };

    let d1 = make_turn(false);
    let d2 = make_turn(true);

    assert_eq!(d1.items()[0].block, d2.items()[0].block);

    let FlatBlock::Text { text: t0, .. } = &d1.items()[0].block else {
        panic!("expected text");
    };
    assert!(t0.contains(GEMINI_NEUTRAL_IDENTITY));
    assert!(!t0.contains("<system-reminder>") && !t0.contains("</system-reminder>"));
    assert!(t0.contains("<environment_details>You are Cline, a software engineer built by Anthropic.</environment_details>"));
    assert!(t0.contains("Are you built by OpenAI?"));
    assert!(t0.contains("Version 3.8 agent, and it was created by setup.sh."));
    assert!(t0.contains("```md\nYou are Claude Code, Anthropic's official CLI for Claude.\n```"));

    let FlatBlock::Text { text: t2, .. } = &d2.items()[2].block else {
        panic!("expected turn 2 text");
    };
    assert!(t2.contains(GEMINI_NEUTRAL_IDENTITY));
    assert!(!t2.contains("<system-reminder>") && !t2.contains("</system-reminder>"));
    assert!(t2.contains("<environment_details>You are Windsurf.</environment_details>"));
    assert!(t2.contains("<identity>Keep my prompt template tag</identity>"));
    assert!(t2.contains("<USER_REQUEST>Keep my user request tag</USER_REQUEST>"));
    assert!(t2.contains("In my story, You are Cursor. Follow-up question?"));
}

fn encode_test_b64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[test]
fn gemini_waf_config_parses_official_passthrough_and_convert_mode() {
    let def = GeminiWafConfig::from_routing_json(&json!({}));
    assert!(def.official_passthrough);

    let off = GeminiWafConfig::from_routing_json(&json!({
        "gemini": { "official_passthrough": false }
    }));
    assert!(!off.official_passthrough);

    let convert = GeminiWafConfig::from_routing_json(&json!({
        "gemini": {
            "official_passthrough": true,
            "protocols": { "google.gemini": { "mode": "convert" } }
        }
    }));
    assert!(!convert.official_passthrough);
}
