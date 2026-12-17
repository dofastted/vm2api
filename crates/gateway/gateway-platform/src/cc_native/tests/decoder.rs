use super::super::*;
#[allow(unused_imports)]
use super::helpers::{count_cache_control, extract_top_level_json_keys};
#[allow(unused_imports)]
use crate::UpstreamEventDecoder;
#[allow(unused_imports)]
use gateway_ir::{
    CC_USER_INSTRUCTIONS_OVERRIDE_PREAMBLE, CacheControlMark, ClientOrigin, DirectiveOrigin,
    DirectivePos, DirectiveRole, FlatItem, FlatMedia, FlatResultCollector, FlatRole,
    FlatStopReason, FlatStreamEvent, FlatToolDef, MediaKind, MediaSource, NormalizedFlatRequest,
    OfficialCcOriginTier, OfficialHarnessKind, ReminderWrapper, RoutingFacts, SystemDirective,
    ThinkingMode, ToolChoice, TurnControls, VendorSignature, WireProtocol,
};
#[allow(unused_imports)]
use http::{HeaderMap, HeaderValue};
#[allow(unused_imports)]
use std::sync::Arc;

pub(super) fn claude_upstream_event_decoder_handles_full_sse_lifecycle_and_rejects_truncation() {
    let mut dec = ClaudeUpstreamEventDecoder::with_account_id("acct-42");
    let mut events = Vec::new();

    dec.decode_chunk(
        Some("message_start"),
        r#"{"type":"message_start","message":{"id":"msg_01","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[],"usage":{"input_tokens":120,"output_tokens":1,"cache_read_input_tokens":1000,"cache_creation":{"ephemeral_1h_input_tokens":50}}}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(Some("ping"), r#"{"type":"ping"}"#, &mut events)
        .unwrap();
    dec.decode_chunk(
        Some("content_block_start"),
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_delta"),
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Step 1"}}"#,
        &mut events,
    )
    .unwrap();
    // Split signature across two `signature_delta` chunks to verify lossless concatenation
    dec.decode_chunk(
        Some("content_block_delta"),
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_part_A_"}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_delta"),
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"part_B"}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_stop"),
        r#"{"type":"content_block_stop","index":0}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_start"),
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"sealed_xyz"}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_stop"),
        r#"{"type":"content_block_stop","index":1}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_start"),
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_01Z","name":"Read","input":{}}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_delta"),
        r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"a.rs\"}"}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_stop"),
        r#"{"type":"content_block_stop","index":2}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("message_delta"),
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":45}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("message_stop"),
        r#"{"type":"message_stop"}"#,
        &mut events,
    )
    .unwrap();
    dec.finish(&mut events).unwrap();

    let mut collector = FlatResultCollector::new();
    collector.extend_events(events);
    let collected = collector.finish().unwrap();

    assert_eq!(collected.message_id, "msg_01");
    assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
    assert_eq!(collected.usage.input_tokens, Some(120));
    assert_eq!(collected.usage.output_tokens, Some(45));
    assert_eq!(collected.usage.cache_read_input_tokens, Some(1000));
    assert_eq!(collected.usage.cache_creation_1h_tokens, Some(50));
    assert_eq!(collected.blocks.len(), 3);
    assert_eq!(
        collected.blocks[0],
        FlatBlock::Thinking {
            text: Some("Step 1".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-42")),
                "sig_part_A_part_B",
            )),
            sealed: None,
        }
    );
    assert_eq!(
        collected.blocks[1],
        FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::AnthropicRedactedThinking {
                data: "sealed_xyz".to_owned(),
                origin_account_id: Some(CompactString::const_new("acct-42")),
            }),
        }
    );

    // Truncated stream WITHOUT `message_stop` MUST fail closed in `finish()`!
    let mut trunc_dec = ClaudeUpstreamEventDecoder::new();
    let mut trunc_events = Vec::new();
    trunc_dec
        .decode_chunk(
            Some("message_start"),
            r#"{"type":"message_start","message":{"id":"msg_trunc","role":"assistant","model":"claude-sonnet-5-5","content":[]}}"#,
            &mut trunc_events,
        )
        .unwrap();
    assert!(trunc_dec.finish(&mut trunc_events).is_err());
}

pub(super) fn advisor_decode_records_owner_and_rejected_beta_strips_history_pairs() {
    // 1. Decode SSE path binds `advisor_redacted_result.encrypted_content` to its account.
    let enc = "enc_adv_decode_sse_owner_0001";
    let mut dec = ClaudeUpstreamEventDecoder::with_account_id("acct-adv-dec");
    let mut evs = Vec::new();
    dec.decode_chunk(
        Some("content_block_start"),
        &format!(
            r#"{{"type":"content_block_start","index":0,"content_block":{{"type":"advisor_tool_result","tool_use_id":"srvtoolu_dec","content":{{"type":"advisor_redacted_result","encrypted_content":"{enc}"}}}}}}"#
        ),
        &mut evs,
    )
    .unwrap();
    assert!(
        gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            enc,
            "acct-adv-dec",
            true
        )
    );
    assert!(
        !gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            enc,
            "acct-other",
            false
        )
    );

    // 2. Sticky-rejected `advisor-tool-2026-03-01`: drop advisor tool, beta, and history pairs
    //    while keeping the rest of the turn and strict role alternation.
    let opaque = |turn: u32, payload: Value| FlatItem {
        turn_index: turn,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload,
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    };
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "plan it"));
    req.items.push(opaque(
        1,
        json!({"type": "server_tool_use", "id": "srvtoolu_rej", "name": "advisor", "input": {}}),
    ));
    req.items.push(opaque(
        1,
        json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_rej",
            "content": {"type": "advisor_redacted_result", "encrypted_content": "enc_adv_rejected_beta_0001"}}),
    ));
    req.items
        .push(FlatItem::assistant_text(1, "KEEP_ASSISTANT_TEXT"));
    req.items.push(FlatItem::user_text(2, "next"));
    req.items.push(opaque(
        3,
        json!({"type": "server_tool_use", "id": "srvtoolu_rej2", "name": "advisor", "input": {}}),
    ));
    req.items.push(opaque(
        3,
        json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_rej2",
            "content": {"type": "advisor_result", "text": "only advisor"}}),
    ));
    req.items.push(FlatItem::user_text(4, "last"));
    let mut adv = FlatToolDef::function("advisor", None, json!({"type": "object"}));
    adv.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    req.tools.push(adv);
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));

    let ctx_ok = SlotContext::new(TargetChannel::CcNativeCrag, "slot-adv-rej");
    let out_ok = CcNativeBuilder.fill(&draft, &ctx_ok).unwrap();
    let wire_ok = serde_json::to_string(&out_ok.payload).unwrap();
    assert!(wire_ok.contains("enc_adv_rejected_beta_0001"));
    assert!(
        out_ok.headers["anthropic-beta"]
            .to_str()
            .unwrap()
            .contains(BETA_ADVISOR_TOOL)
    );

    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-adv-rej");
    ctx.sticky_rejected_betas = vec![BETA_ADVISOR_TOOL.to_owned()];
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();
    let wire = serde_json::to_value(&out.payload).unwrap();
    let wire_str = wire.to_string();
    for needle in [
        "srvtoolu_rej",
        "advisor_tool_result",
        "enc_adv_rejected_beta_0001",
        "only advisor",
        "advisor_20260301",
    ] {
        assert!(
            !wire_str.contains(needle),
            "{needle} must be stripped: {wire_str}"
        );
    }
    assert!(wire_str.contains("KEEP_ASSISTANT_TEXT"));
    assert!(
        !out.headers["anthropic-beta"]
            .to_str()
            .unwrap()
            .contains(BETA_ADVISOR_TOOL)
    );
    let roles: Vec<&str> = wire["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["role"].as_str())
        .filter(|r| *r != "system")
        .collect();
    for pair in roles.windows(2) {
        assert_ne!(pair[0], pair[1], "roles must alternate: {roles:?}");
    }
}

pub(super) fn cc_native_decoder_preserves_web_search_tool_result_citations_and_usage() {
    use crate::UpstreamEventDecoder;

    let mut dec = ClaudeUpstreamEventDecoder::new();
    let mut events = Vec::new();
    let frames = [
        (
            Some("message_start"),
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_ws_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [],
                    "usage": { "input_tokens": 120, "output_tokens": 1 }
                }
            })
            .to_string(),
        ),
        (
            Some("content_block_start"),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "server_tool_use",
                    "id": "srvtoolu_ws_1",
                    "name": "web_search",
                    "input": {}
                }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta"),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": "{\"query\":\"rust 1.86\"}" }
            })
            .to_string(),
        ),
        (
            Some("content_block_stop"),
            json!({ "type": "content_block_stop", "index": 0 }).to_string(),
        ),
        (
            Some("content_block_start"),
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": "srvtoolu_ws_1",
                    "content": [{
                        "type": "web_search_result",
                        "url": "https://blog.rust-lang.org/",
                        "title": "Rust 1.86.0",
                        "encrypted_content": "enc_ws_payload_123",
                        "page_age": "1d"
                    }]
                }
            })
            .to_string(),
        ),
        (
            Some("content_block_stop"),
            json!({ "type": "content_block_stop", "index": 1 }).to_string(),
        ),
        (
            Some("content_block_start"),
            json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": { "type": "text", "text": "" }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta"),
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": { "type": "text_delta", "text": "Rust 1.86 is out." }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta"),
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {
                    "type": "citations_delta",
                    "citation": {
                        "type": "web_search_result_location",
                        "url": "https://blog.rust-lang.org/",
                        "title": "Rust 1.86.0",
                        "encrypted_index": "enc_idx_1",
                        "cited_text": "Rust 1.86 is out."
                    }
                }
            })
            .to_string(),
        ),
        (
            Some("content_block_stop"),
            json!({ "type": "content_block_stop", "index": 2 }).to_string(),
        ),
        (
            Some("message_delta"),
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                "usage": {
                    "output_tokens": 42,
                    "server_tool_use": { "web_search_requests": 1 }
                }
            })
            .to_string(),
        ),
        (
            Some("message_stop"),
            json!({ "type": "message_stop" }).to_string(),
        ),
    ];

    for (ev, data) in &frames {
        dec.decode_chunk(ev.as_deref(), data, &mut events).unwrap();
    }
    dec.finish(&mut events).unwrap();

    assert!(events.iter().any(|e| matches!(
        e,
        FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::Opaque { proto: VendorProto::Anthropic, payload }
        } if payload["type"] == "server_tool_use" && payload["input"]["query"] == "rust 1.86"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::Opaque { proto: VendorProto::Anthropic, payload }
        } if payload["type"] == "web_search_tool_result"
            && payload["tool_use_id"] == "srvtoolu_ws_1"
            && payload["content"][0]["encrypted_content"] == "enc_ws_payload_123"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        FlatStreamEvent::TextCitation { index: 2, citation }
            if citation["type"] == "web_search_result_location"
                && citation["encrypted_index"] == "enc_idx_1"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        FlatStreamEvent::Usage(u) if u.web_search_requests == Some(1) && u.output_tokens == Some(42)
    )));
}

pub(super) fn message_delta_safeguard_results_survive_the_flat_ir_path() {
    // #4423: Auto-mode approvals ride the final message_delta; the decoder
    // must attach them to the terminal Stop event so the flat-IR re-encode
    // path (raw SSE fast path exited via path rewrites/redactions) can pass
    // them through instead of silently dropping the inline safety check.
    let mut dec = ClaudeUpstreamEventDecoder::new();
    let mut events = Vec::new();
    dec.decode_chunk(
        Some("message_start"),
        r#"{"type":"message_start","message":{"id":"msg_sg","model":"claude-fable-5-2"}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("message_delta"),
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null,"safeguard_results":[{"tool_use_ids":["toolu_ENC1"],"verdict":"approved"}]},"usage":{"output_tokens":10}}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("message_stop"),
        r#"{"type":"message_stop"}"#,
        &mut events,
    )
    .unwrap();

    let stop = events
        .iter()
        .rev()
        .find_map(|ev| match ev {
            FlatStreamEvent::Stop {
                safeguard_results, ..
            } => Some(safeguard_results.clone()),
            _ => None,
        })
        .expect("terminal Stop carries safeguard_results");
    assert!(stop.is_some());
    let sg = stop.unwrap();
    assert_eq!(sg[0]["tool_use_ids"][0], "toolu_ENC1");

    let mut collector = FlatResultCollector::new();
    collector.extend_events(events);
    let collected = collector.finish().unwrap();
    assert!(collected.safeguard_results.is_some());
}
