use super::*;
use crate::wire::{ClientResponseRenderer, ClientStreamEncoder};
use bytes::BytesMut;
use gateway_ir::{
    CanonicalStreamError, CollectedFlatResponse, FlatResultCollector, FlatStopReason,
    FlatStreamEvent, FlatUsage,
};
use http::HeaderValue;

#[test]
fn advisor_encrypted_content_extraction_owner_lineage_and_native_json_recording() {
    // Standard `advisor_tool_result.content` shape and legacy top-level shapes.
    let std_blk = json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_x",
        "content": {"type": "advisor_redacted_result", "encrypted_content": "enc_adv_std_0001"}});
    assert_eq!(
        advisor_redacted_encrypted_content(&std_blk),
        Some("enc_adv_std_0001")
    );
    let legacy =
        json!({"type": "advisor_redacted_result", "encrypted_content": "enc_adv_top_0001"});
    assert_eq!(
        advisor_redacted_encrypted_content(&legacy),
        Some("enc_adv_top_0001")
    );
    let legacy_str = json!({"type": "advisor_redacted_result", "content": "enc_adv_str_0001"});
    assert_eq!(
        advisor_redacted_encrypted_content(&legacy_str),
        Some("enc_adv_str_0001")
    );
    let plain = json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_x",
        "content": {"type": "advisor_result", "text": "ok"}});
    assert_eq!(advisor_redacted_encrypted_content(&plain), None);

    // Lineage: unknown is allowed unless switched/purified; known must match; invalid never.
    let enc = "enc_adv_lineage_owner_a_0001";
    assert!(advisor_encrypted_content_allowed_on_account(
        enc, "acct-a", false
    ));
    assert!(!advisor_encrypted_content_allowed_on_account(
        enc, "acct-a", true
    ));
    record_advisor_encrypted_content_owner(enc, "acct-a");
    assert!(advisor_encrypted_content_allowed_on_account(
        enc, "acct-a", true
    ));
    assert!(!advisor_encrypted_content_allowed_on_account(
        enc, "acct-b", false
    ));
    mark_advisor_encrypted_content_invalid(enc);
    assert!(!advisor_encrypted_content_allowed_on_account(
        enc, "acct-a", false
    ));

    // Non-streaming native JSON passthrough records the issuing account.
    let native = json!({
        "id": "msg_adv_native", "type": "message", "role": "assistant",
        "model": "claude-sonnet-5-5", "stop_reason": "end_turn",
        "content": [
            {"type": "server_tool_use", "id": "srvtoolu_native", "name": "advisor", "input": {}},
            {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_native",
             "content": {"type": "advisor_redacted_result", "encrypted_content": "enc_adv_native_json_0001"}},
            {"type": "text", "text": "done"}
        ],
        "usage": {"input_tokens": 3, "output_tokens": 2}
    });
    finalize_native_anthropic_json(
        &serde_json::to_vec(&native).unwrap(),
        Some("acct-native"),
        None,
        None,
        None,
    )
    .unwrap();
    assert!(advisor_encrypted_content_allowed_on_account(
        "enc_adv_native_json_0001",
        "acct-native",
        true
    ));
    assert!(!advisor_encrypted_content_allowed_on_account(
        "enc_adv_native_json_0001",
        "acct-other",
        false
    ));
}

#[test]
fn anthropic_parse_distinguishes_official_env_from_environment_variables_and_handles_2_1_337_reminders()
 {
    let mut headers = HeaderMap::new();
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219,per-turn-control-2026-07-01"),
    );

    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "stream": true,
        "max_tokens": 16384,
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": "high"},
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=cli; cch=00000;"},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
            {
                "type": "text",
                "text": "# Environment Variables\nSet API_URL before running tests.",
                "cache_control": {"type": "ephemeral", "ttl": "1h", "scope": "global"}
            }
        ],
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "<system-reminder id=\"0123456789abcdef0123\">\nCLAUDE.md project instructions\n</system-reminder id=\"0123456789abcdef0123\">"
                    },
                    {
                        "type": "text",
                        "text": "<system-reminder>\nAttribution for git commits and pull requests you create from here on:\n- End git commit messages with:\nCo-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>\n</system-reminder>"
                    },
                    {
                        "type": "text",
                        "text": "<pasted_content id=\"beef\">raw pasted snippet</pasted_content id=\"beef\">"
                    },
                    {
                        "type": "text",
                        "text": "Fix the parser bug in src/main.rs"
                    }
                ]
            },
            {
                "role": "system",
                "output_config": {"effort": "medium"},
                "content": [
                    {
                        "type": "text",
                        "text": "# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /tmp/repo\n - Platform: linux",
                        "cache_control": {"type": "ephemeral", "ttl": "1h"}
                    },
                    {
                        "type": "tool_addition",
                        "tool": {"type": "tool_definition", "definition": {"name": "WebSearch", "input_schema": {"type": "object"}}}
                    }
                ]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Inspecting...", "signature": "sig_cr_accA_mock12345678901234567890"},
                    {"type": "redacted_thinking", "data": "sealed_redacted_blob"},
                    {"type": "tool_use", "id": "toolu_01", "name": "Read", "input": {"file_path": "src/main.rs"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_01",
                        "content": [
                            {"type": "text", "text": "fn main() {}"},
                            {"type": "tool_reference", "tool_name": "WebFetch"}
                        ]
                    }
                ]
            },
            {
                "role": "system",
                "output_config": {"effort": "low"},
                "content": []
            }
        ]
    }))
    .unwrap();

    let facts = AnthropicWireParser.extract_facts(&raw, &headers).unwrap();
    assert_eq!(facts.requested_model, "claude-sonnet-5-5");
    assert!(facts.stream);
    assert!(facts.has_tools);
    assert!(facts.has_sealed_context);
    assert!(facts.tail_text_8kb.len() <= MAX_TAIL_TEXT_BYTES);

    let norm = AnthropicWireParser
        .parse_normalized(&raw, &headers)
        .unwrap();

    // system[0..1] -> TopSystemBoilerplate; `# Environment Variables` -> CustomSystem (NEVER OfficialEnvBlock!)
    assert_eq!(
        norm.directives[0].origin,
        DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
    );
    assert_eq!(
        norm.directives[1].origin,
        DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
    );
    assert_eq!(norm.directives[2].origin, DirectiveOrigin::CustomSystem);
    assert!(
        norm.directives[2]
            .text
            .starts_with("# Environment Variables")
    );
    // #3084: global scope stripped on CustomSystem
    assert_eq!(
        norm.directives[2]
            .cache_control
            .as_ref()
            .and_then(|c| c.scope.as_deref()),
        None
    );

    // Commit Attribution extracted as OfficialAttributionBlock; messages[1] `# Environment` as OfficialEnvBlock
    assert!(norm.directives.iter().any(|d| {
        d.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialAttributionBlock)
    }));
    let env_dir = norm
        .directives
        .iter()
        .find(|d| {
            d.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock)
        })
        .expect("must detect real # Environment block");
    assert!(
        env_dir
            .turn_controls
            .as_ref()
            .unwrap()
            .output_config
            .is_some()
    );

    // Trailing pure control `role: "system"` preserved as MidTurnContext with `is_pure_output_control`
    let pure_ctrl = norm.directives.last().unwrap();
    assert_eq!(pure_ctrl.origin, DirectiveOrigin::MidTurnContext);
    assert!(
        pure_ctrl
            .turn_controls
            .as_ref()
            .unwrap()
            .is_pure_output_control(&pure_ctrl.text)
    );

    // Hex-ID `<system-reminder>` item has `is_system_context = true`; `<pasted_content>` is readonly;
    // `first_real_user_text_for_fp3` skips reminder and `<pasted_content>`? Note `<pasted_content>` is user block (`is_system_context = false`).
    assert!(norm.items[0].is_system_context);
    assert!(!norm.items[1].is_system_context);
    assert!(norm.items[1].readonly_protected);
    assert_eq!(
        norm.items[2].block,
        FlatBlock::text("Fix the parser bug in src/main.rs")
    );

    // Thinking signature extracted `accA` owner from `sig_cr_accA_...`
    let has_acc_a_sig = norm.items.iter().any(|it| match &it.block {
        FlatBlock::Thinking {
            signature: Some(sig),
            ..
        } => sig.origin_account_id.as_deref() == Some("accA"),
        _ => false,
    });
    assert!(has_acc_a_sig);

    // ToolResult preserved `loaded_tools` (`WebFetch`)
    let has_loaded = norm.items.iter().any(|it| match &it.block {
        FlatBlock::ToolResult { loaded_tools, .. } => loaded_tools == &["WebFetch"],
        _ => false,
    });
    assert!(has_loaded);
}

#[test]
fn anthropic_keepalive_tracks_only_open_client_blocks() {
    let heartbeat = |encoder: &mut AnthropicStreamEncoder| {
        let mut out = BytesMut::new();
        encoder.keepalive(&mut out);
        out.freeze()
    };
    let ping = crate::build_ping_keepalive();
    for (ua, noop) in [
        ("ordinary-client", false),
        ("claude-cli/2.1.192", false),
        ("claude-cli/2.1.193", true),
        ("claude-cli/2.1.346", true),
    ] {
        let mut encoder = AnthropicStreamEncoder::new().with_user_agent(ua);
        let mut out = BytesMut::new();
        encoder
            .encode(
                FlatStreamEvent::ThinkingStart {
                    index: 5,
                    item_id: None,
                },
                &mut out,
            )
            .unwrap();
        assert!(out.is_empty());
        assert_eq!(heartbeat(&mut encoder), ping);
        let events = [
            (
                FlatStreamEvent::ThinkingDelta {
                    index: 5,
                    text: "think".into(),
                },
                "thinking_delta",
            ),
            (
                FlatStreamEvent::TextDelta {
                    index: 6,
                    text: "answer".into(),
                    phase: None,
                },
                "text_delta",
            ),
            (
                FlatStreamEvent::ToolCallStart {
                    is_custom: false,
                    index: 7,
                    call_id: "toolu_test".into(),
                    name: "Read".into(),
                    signature: None,
                    namespace: None,
                },
                "input_json_delta",
            ),
        ];
        for (index, (event, kind)) in events.into_iter().enumerate() {
            encoder.encode(event, &mut out).unwrap();
            let expected = if noop {
                crate::build_claude_code_noop_delta_keepalive(index, kind).unwrap()
            } else {
                ping.clone()
            };
            assert_eq!(heartbeat(&mut encoder), expected, "{ua} {kind}");
        }
        encoder
            .encode(
                FlatStreamEvent::ToolCallEnd {
                    index: 7,
                    call_id: None,
                },
                &mut out,
            )
            .unwrap();
        assert_eq!(heartbeat(&mut encoder), ping);
        encoder
            .encode(
                FlatStreamEvent::Stop {
                    reason: FlatStopReason::EndTurn,
                    stop_sequence: None,
                    safeguard_results: None,
                },
                &mut out,
            )
            .unwrap();
        assert!(heartbeat(&mut encoder).is_empty());
        let mut failed = AnthropicStreamEncoder::new().with_user_agent(ua);
        failed
            .encode(
                FlatStreamEvent::Error(CanonicalStreamError {
                    code: "overloaded_error".into(),
                    message: "busy".into(),
                    status: 529,
                    retryable: true,
                    is_context_length_exceeded: false,
                }),
                &mut out,
            )
            .unwrap();
        assert!(heartbeat(&mut failed).is_empty());
    }
}

#[test]
fn anthropic_stream_encoder_enforces_contiguous_zero_based_indices_empty_tool_input_no_done_and_truncation_safety()
 {
    let mut enc = AnthropicStreamEncoder::new();
    let mut out = BytesMut::new();

    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_test_1".to_owned(),
            model: "claude-sonnet-5-5".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(150),
            cache_read_input_tokens: Some(100),
            ..Default::default()
        }),
        // Empty ThinkingStart at index 0 (never receives delta) -> skipped!
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: None,
        },
        // Foreign Responses encrypted_content at index 1 -> skipped!
        FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::ResponsesEncryptedContent {
                item_id: Some("rs_1".to_owned()),
                encrypted_content: "foreign".to_owned(),
                summary: vec![],
            },
        },
        // Real text at upstream index 5 -> MUST become client index 0!
        FlatStreamEvent::TextDelta {
            index: 5,
            text: "Checking file.".to_owned(),
            phase: None,
        },
        // Nameless tool call at upstream index 7 -> skipped!
        FlatStreamEvent::ToolCallStart {
            index: 7,
            call_id: "bad".to_owned(),
            name: "  ".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallEnd {
            index: 7,
            call_id: None,
        },
        // Valid tool call at upstream index 9 -> MUST become client index 1 with `"input":{}`!
        FlatStreamEvent::ToolCallStart {
            index: 9,
            call_id: "toolu_valid".to_owned(),
            name: "Read".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 9,
            call_id: None,
            partial_json: "{\"path\":\"a.rs\"}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 9,
            call_id: None,
        },
        FlatStreamEvent::Usage(FlatUsage {
            output_tokens: Some(25),
            ..Default::default()
        }),
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut out).unwrap();
    }
    enc.finish(&mut out).unwrap();

    let sse = std::str::from_utf8(&out).unwrap();
    assert!(
        !sse.contains("[DONE]"),
        "Anthropic SSE must NEVER emit [DONE]"
    );
    assert!(
        sse.contains("\"index\":0,\"content_block\":{\"text\":\"\",\"type\":\"text\"}")
            || sse.contains("\"index\":0")
    );
    assert!(sse.contains("\"index\":1"));
    assert!(!sse.contains("\"index\":2"));
    assert!(!sse.contains("\"index\":5"));
    assert!(!sse.contains("\"index\":9"));
    assert!(sse.contains("\"input\":{}"));
    assert!(sse.contains("\"stop_reason\":\"tool_use\""));
    assert!(sse.contains("event: message_stop\n"));

    // Non-streaming renderer symmetry check
    let collected = collector.finish().unwrap();
    let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
    let json_body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(json_body["stop_reason"], "tool_use");
    assert_eq!(json_body["content"].as_array().unwrap().len(), 2);
    assert_eq!(json_body["content"][1]["input"], json!({"path": "a.rs"}));

    // Truncated stream (missing Stop) MUST NOT emit `message_stop`!
    let mut trunc_enc = AnthropicStreamEncoder::new();
    let mut trunc_out = BytesMut::new();
    trunc_enc
        .encode(
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "partial".to_owned(),
                phase: None,
            },
            &mut trunc_out,
        )
        .unwrap();
    trunc_enc.finish(&mut trunc_out).unwrap();
    let trunc_sse = std::str::from_utf8(&trunc_out).unwrap();
    assert!(!trunc_sse.contains("message_stop"));
    assert!(!trunc_sse.contains("[DONE]"));
}

#[test]
fn stream_encoder_preserves_cache_creation_split_service_tier_and_binds_raw_signature_owner() {
    let raw_real_sig = "EqoBCkYIARACGAIiQRealAnthropicSignatureWithoutPrefix0123456789";
    let raw_redacted = "Ev4BCkYIARACGAIiQRealRedactedThinkingPayload0123456789abcdef";

    let mut enc = AnthropicStreamEncoder::new().with_service_tier("standard");
    let mut out = BytesMut::new();
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_sig_bind".to_owned(),
            model: "claude-sonnet-5-5".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(42),
            output_tokens: Some(1),
            cache_read_input_tokens: Some(1024),
            cache_creation_input_tokens: Some(2560),
            cache_creation_5m_tokens: Some(512),
            cache_creation_1h_tokens: Some(2048),
            reasoning_tokens: None,
            web_search_requests: None,
            ..Default::default()
        }),
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: None,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "Checking invariants.".to_owned(),
        },
        FlatStreamEvent::ThinkingSignature {
            index: 0,
            signature: VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-owner-alpha")),
                raw_real_sig,
            ),
        },
        FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::AnthropicRedactedThinking {
                data: raw_redacted.to_owned(),
                origin_account_id: Some(CompactString::const_new("acct-owner-alpha")),
            },
        },
        FlatStreamEvent::TextDelta {
            index: 2,
            text: "Done.".to_owned(),
            phase: None,
        },
        FlatStreamEvent::Usage(FlatUsage {
            output_tokens: Some(19),
            ..Default::default()
        }),
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut out).unwrap();
    }
    enc.finish(&mut out).unwrap();

    let sse = std::str::from_utf8(&out).unwrap();
    assert!(sse.contains("\"ephemeral_1h_input_tokens\":2048"));
    assert!(sse.contains("\"ephemeral_5m_input_tokens\":512"));
    assert!(sse.contains("\"service_tier\":\"standard\""));
    // Wire signature stays 100% unmutated (zero `sig_cr_` prefix injection on real signatures).
    assert!(sse.contains(&format!("\"signature\":\"{raw_real_sig}\"")));

    let collected = collector.finish().unwrap();
    let rendered = AnthropicResponseRenderer
        .render_with_service_tier(&collected, Some("standard"))
        .unwrap();
    let rendered_json: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(
        rendered_json["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
        2048
    );
    assert_eq!(
        rendered_json["usage"]["cache_creation"]["ephemeral_5m_input_tokens"],
        512
    );
    assert_eq!(rendered_json["usage"]["service_tier"], "standard");

    // Turn 2 replay: client echoes raw unprefixed `signature` and `redacted_thinking.data`;
    // `AnthropicWireParser` resolves `origin_account_id == Some("acct-owner-alpha")`!
    let turn2_raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "messages": [
            { "role": "user", "content": "Hello" },
            {
                "role": "assistant",
                "content": [
                    { "type": "thinking", "thinking": "Checking invariants.", "signature": raw_real_sig },
                    { "type": "redacted_thinking", "data": raw_redacted },
                    { "type": "text", "text": "Done." }
                ]
            },
            { "role": "user", "content": "Next step" }
        ]
    }))
    .unwrap();
    let turn2_norm = AnthropicWireParser
        .parse_normalized(&turn2_raw, &HeaderMap::new())
        .unwrap();
    match &turn2_norm.items[1].block {
        FlatBlock::Thinking {
            signature: Some(sig),
            ..
        } => assert_eq!(sig.origin_account_id.as_deref(), Some("acct-owner-alpha")),
        other => panic!("expected signed Thinking, got {other:?}"),
    }
    match &turn2_norm.items[2].block {
        FlatBlock::Thinking {
            sealed:
                Some(SealedBlob::AnthropicRedactedThinking {
                    origin_account_id, ..
                }),
            ..
        } => assert_eq!(origin_account_id.as_deref(), Some("acct-owner-alpha")),
        other => panic!("expected AnthropicRedactedThinking, got {other:?}"),
    }
}

#[test]
fn parses_text_document_source_and_whitelisted_request_class_headers() {
    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "document",
                        "source": {
                            "type": "text",
                            "media_type": "text/plain",
                            "data": "plain text doc\nline 2"
                        }
                    },
                    {
                        "type": "document",
                        "source": {
                            "type": "base64",
                            "media_type": "application/pdf",
                            "data": "JVBERi0xLjcKMSAwIG9iago8PCAvVHlwZSAvQ2F0YWxvZyA+PgplbmRvYmoKJSVFT0YK"
                        }
                    }
                ]
            },
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_doc_1",
                        "name": "Read",
                        "input": { "file_path": "notes.txt" }
                    }
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_doc_1",
                        "content": [
                            {
                                "type": "document",
                                "source": {
                                    "type": "text",
                                    "data": "nested tool text doc"
                                }
                            }
                        ]
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let mut hdrs = HeaderMap::new();
    hdrs.insert("x-claude-code-request-class", "Subagent".parse().unwrap());
    hdrs.insert(
        "x-claude-1p-request-class",
        "Blocking-Subagent".parse().unwrap(),
    );

    let parsed = AnthropicWireParser.parse_normalized(&raw, &hdrs).unwrap();
    match &parsed.items[0].block {
        FlatBlock::Media(m) => {
            assert_eq!(m.kind, MediaKind::Document);
            assert_eq!(m.media_type.as_str(), "text/plain");
            assert_eq!(
                m.source,
                MediaSource::Text {
                    data: "plain text doc\nline 2".to_owned()
                }
            );
        }
        other => panic!("expected MediaSource::Text document, got {other:?}"),
    }
    match &parsed.items[1].block {
        FlatBlock::Media(m) => {
            assert_eq!(m.media_type.as_str(), "application/pdf");
            assert_eq!(
                m.source,
                MediaSource::Base64 {
                    data: "JVBERi0xLjcKMSAwIG9iago8PCAvVHlwZSAvQ2F0YWxvZyA+PgplbmRvYmoKJSVFT0YK"
                        .to_owned()
                }
            );
        }
        other => panic!("expected Base64 PDF document, got {other:?}"),
    }
    match &parsed.items[3].block {
        FlatBlock::ToolResult { attachments, .. } => {
            assert_eq!(attachments.len(), 1);
            assert_eq!(attachments[0].media_type.as_str(), "text/plain");
            assert_eq!(
                attachments[0].source,
                MediaSource::Text {
                    data: "nested tool text doc".to_owned()
                }
            );
        }
        other => panic!("expected ToolResult with text attachment, got {other:?}"),
    }
    assert_eq!(
        parsed
            .passthrough
            .extra_fields
            .get("inbound_cc_request_class")
            .and_then(Value::as_str),
        Some("subagent")
    );
    assert_eq!(
        parsed
            .passthrough
            .extra_fields
            .get("inbound_cc_1p_request_class")
            .and_then(Value::as_str),
        Some("blocking-subagent")
    );

    // Negative guard: unknown or cross-header request-class falls back to `"main"`.
    let mut bad_hdrs = HeaderMap::new();
    bad_hdrs.insert(
        "x-claude-code-request-class",
        "blocking-subagent".parse().unwrap(),
    );
    bad_hdrs.insert("x-claude-1p-request-class", "compaction".parse().unwrap());
    let parsed_bad = AnthropicWireParser
        .parse_normalized(&raw, &bad_hdrs)
        .unwrap();
    assert_eq!(
        parsed_bad
            .passthrough
            .extra_fields
            .get("inbound_cc_request_class")
            .and_then(Value::as_str),
        Some("main")
    );
    assert_eq!(
        parsed_bad
            .passthrough
            .extra_fields
            .get("inbound_cc_1p_request_class")
            .and_then(Value::as_str),
        Some("main")
    );
}

#[test]
fn boilerplate_classification_strips_2_1_337_and_future_but_preserves_compact_and_explore() {
    let headers = HeaderMap::new();
    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "system": [
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
            {"type": "text", "text": "# Harness\n - Prefer the dedicated file/search tools over shell commands when one fits.\n# Finishing work\nEnding your turn means your work stops there until asked to continue."},
            {"type": "text", "text": "This iteration of Claude is Claude Nova 6.0, the newest model in Anthropic's Claude 6 family."},
            {"type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations."},
            {"type": "text", "text": "You are a file search specialist for Claude Code. Explore the repo quickly."},
            {"type": "text", "text": "Always reply in concise bullet points."}
        ],
        "messages": [{"role": "user", "content": "Go"}]
    }))
    .unwrap();
    let parsed = AnthropicWireParser
        .parse_normalized(&raw, &headers)
        .unwrap();

    let bp_count = parsed
        .directives
        .iter()
        .filter(|d| {
            d.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
        })
        .count();
    assert_eq!(
        bp_count, 3,
        "only the 3 official boilerplate blocks should be TopSystemBoilerplate"
    );

    let custom_texts: Vec<&str> = parsed
        .directives
        .iter()
        .filter(|d| d.origin == DirectiveOrigin::CustomSystem)
        .map(|d| d.text.as_str())
        .collect();
    assert!(
        custom_texts
            .iter()
            .any(|t| t.contains("summarizing conversations")),
        "/compact summarizer prompt must NOT be misclassified as boilerplate"
    );
    assert!(
        custom_texts
            .iter()
            .any(|t| t.contains("file search specialist for Claude Code")),
        "Explore subagent prompt must NOT be misclassified as boilerplate"
    );
    assert!(
        custom_texts
            .iter()
            .any(|t| t.contains("concise bullet points"))
    );
}

#[test]
fn anthropic_stream_and_renderer_preserve_compaction_server_tool_use_advisor_and_iterations() {
    use gateway_ir::AttemptIdMap;

    let mut id_map = AttemptIdMap::default();
    id_map.record_tool_id("srvtoolu_client_1", "srvtoolu_up_1");

    let iterations = vec![json!({
        "type": "advisor_message",
        "model": "claude-opus-4-6",
        "input_tokens": 120,
        "output_tokens": 25
    })];

    let mut events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_adv_enc".to_owned(),
            model: "claude-sonnet-5-5".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "compaction",
                    "content": "Compacted state."
                }),
            },
        },
        FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_up_1",
                    "name": "advisor",
                    "input": {"q": "verify"}
                }),
            },
        },
        FlatStreamEvent::SealedThinking {
            index: 2,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "advisor_tool_result",
                    "tool_use_id": "srvtoolu_up_1",
                    "content": {"type": "advisor_result", "text": "Approved."}
                }),
            },
        },
        FlatStreamEvent::TextDelta {
            index: 3,
            text: "Final answer.".to_owned(),
            phase: None,
        },
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(80),
            output_tokens: Some(40),
            ..Default::default()
        }),
        FlatStreamEvent::Stop {
            reason: FlatStopReason::Other(CompactString::const_new("compaction")),
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    for ev in &mut events {
        ev.apply_reverse_mappings(&id_map);
    }

    let mut enc = AnthropicStreamEncoder::new();
    enc.set_usage_iterations(Some(iterations.clone()));
    let mut out = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    collector.set_usage_iterations(Some(iterations));
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut out).unwrap();
    }
    enc.finish(&mut out).unwrap();

    let sse = std::str::from_utf8(&out).unwrap();
    assert!(sse.contains("\"type\":\"compaction\""));
    assert!(sse.contains("\"type\":\"compaction_delta\""));
    assert!(sse.contains("\"type\":\"server_tool_use\""));
    assert!(sse.contains("\"id\":\"srvtoolu_client_1\""));
    assert!(sse.contains("\"type\":\"advisor_tool_result\""));
    assert!(sse.contains("\"tool_use_id\":\"srvtoolu_client_1\""));
    assert!(sse.contains("\"stop_reason\":\"compaction\""));
    assert!(!sse.contains("\"stop_reason\":\"tool_use\""));
    assert!(sse.contains("\"iterations\":["));

    let collected = collector.finish().unwrap();
    let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["stop_reason"], "compaction");
    assert_eq!(body["content"][0]["type"], "compaction");
    assert_eq!(body["content"][1]["type"], "server_tool_use");
    assert_eq!(body["content"][1]["id"], "srvtoolu_client_1");
    assert_eq!(body["content"][2]["type"], "advisor_tool_result");
    assert_eq!(body["content"][2]["tool_use_id"], "srvtoolu_client_1");
    assert_eq!(body["usage"]["iterations"][0]["type"], "advisor_message");
}

#[test]
fn inbound_cache_control_validation_rejects_gt4_and_ttl_inversion() {
    let headers = HeaderMap::new();
    let parser = AnthropicWireParser;

    // 1. >4 breakpoints rejected with InvalidRequest (400)
    let five_bp = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 64,
        "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                {"type": "text", "text": "c", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                {"type": "text", "text": "d", "cache_control": {"type": "ephemeral", "ttl": "5m"}}
            ]}
        ]
    }))
    .unwrap();
    let err_gt4 = parser.parse(&five_bp, &headers).unwrap_err();
    assert!(err_gt4.to_string().contains("exceeds four breakpoints"));

    // 2. 5m before 1h rejected
    let reversed = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 64,
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ]}
        ]
    }))
    .unwrap();
    let err_rev = parser.parse(&reversed, &headers).unwrap_err();
    assert!(err_rev.to_string().contains("1h before 5m"));

    // 3. Omitted TTL (implicit 5m) before 1h rejected
    let omitted_then_1h = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 64,
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ]}
        ]
    }))
    .unwrap();
    assert!(parser.parse(&omitted_then_1h, &headers).is_err());

    // 4. Legal 4 breakpoints (1h -> 5m) accepted
    let legal = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 64,
        "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                {"type": "text", "text": "c", "cache_control": {"type": "ephemeral"}}
            ]}
        ]
    }))
    .unwrap();
    assert!(parser.parse(&legal, &headers).is_ok());
}

#[test]
fn native_anthropic_nonstream_sse_assembly_preserves_official_fields_and_citations() {
    let frames: Vec<(Option<String>, String)> = vec![
        (
            Some("message_start".into()),
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_01official",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-opus-5-5",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "container": null,
                    "stop_details": null,
                    "usage": {
                        "input_tokens": 1384,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "cache_creation": {
                            "ephemeral_5m_input_tokens": 0,
                            "ephemeral_1h_input_tokens": 0
                        },
                        "output_tokens": 1,
                        "service_tier": "standard",
                        "inference_geo": "not_available"
                    }
                }
            })
            .to_string(),
        ),
        (
            Some("content_block_start".into()),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "thinking", "thinking": "", "signature": "" }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta".into()),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "checking pdf" }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta".into()),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "signature_delta", "signature": "sig_valid_official_999" }
            })
            .to_string(),
        ),
        (
            Some("content_block_stop".into()),
            json!({ "type": "content_block_stop", "index": 0 }).to_string(),
        ),
        (
            Some("content_block_start".into()),
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": { "type": "text", "text": "", "citations": [] }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta".into()),
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {
                    "type": "citations_delta",
                    "citation": {
                        "type": "page_location",
                        "cited_text": "Token-XYZ-991",
                        "document_index": 0,
                        "document_title": "test.pdf",
                        "start_page_number": 1,
                        "end_page_number": 2
                    }
                }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta".into()),
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": { "type": "text_delta", "text": "The code is Token-XYZ-991." }
            })
            .to_string(),
        ),
        (
            Some("content_block_stop".into()),
            json!({ "type": "content_block_stop", "index": 1 }).to_string(),
        ),
        (
            Some("content_block_start".into()),
            json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu_up_1",
                    "name": "mcp_alias",
                    "input": {},
                    "caller": { "type": "direct" }
                }
            })
            .to_string(),
        ),
        (
            Some("content_block_delta".into()),
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": { "type": "input_json_delta", "partial_json": "{\"k\":1}" }
            })
            .to_string(),
        ),
        (
            Some("content_block_stop".into()),
            json!({ "type": "content_block_stop", "index": 2 }).to_string(),
        ),
        (
            Some("message_delta".into()),
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "tool_use", "stop_sequence": null, "stop_details": null },
                "usage": { "input_tokens": 0, "output_tokens": 42 },
                "context_management": { "applied_edits": [] }
            })
            .to_string(),
        ),
        (
            Some("message_stop".into()),
            json!({ "type": "message_stop" }).to_string(),
        ),
    ];

    let mut name_map = std::collections::BTreeMap::new();
    name_map.insert("mcp_alias".to_owned(), "orig_tool".to_owned());
    let res = assemble_native_anthropic_message_from_sse(
        &frames,
        Some("acct-official"),
        None,
        None,
        Some(&name_map),
    )
    .unwrap();
    let body: Value = serde_json::from_slice(&res.body_bytes).unwrap();
    assert!(body.as_object().unwrap().contains_key("container"));
    assert!(body.as_object().unwrap().contains_key("stop_details"));
    assert_eq!(body["context_management"], json!({ "applied_edits": [] }));
    assert_eq!(body["usage"]["input_tokens"], 1384);
    assert_eq!(body["usage"]["output_tokens"], 42);
    assert_eq!(body["usage"]["cache_creation_input_tokens"], 0);
    assert_eq!(body["usage"]["cache_read_input_tokens"], 0);
    assert_eq!(body["usage"]["inference_geo"], "not_available");
    assert_eq!(body["usage"]["service_tier"], "standard");
    assert_eq!(body["content"][0]["signature"], "sig_valid_official_999");
    assert_eq!(
        body["content"][1]["citations"][0]["cited_text"],
        "Token-XYZ-991"
    );
    assert_eq!(body["content"][2]["name"], "orig_tool");
    assert_eq!(body["content"][2]["caller"], json!({ "type": "direct" }));
    assert_eq!(res.usage.input_tokens, Some(1384));
    assert_eq!(res.usage.output_tokens, Some(42));
    assert_eq!(res.service_tier.as_deref(), Some("standard"));
    assert_eq!(
        lookup_anthropic_signature_owner("sig_valid_official_999").as_deref(),
        Some("acct-official")
    );
}

#[test]
fn p2_warmup_intercept_parity_with_node_contract() {
    let haiku_req = json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 1,
        "messages": [{ "role": "user", "content": "hi" }]
    });
    assert_eq!(
        detect_warmup_intercept(&haiku_req, true),
        Some(WarmupInterceptKind::HaikuPing)
    );
    // Counterexample: unverified caller does NOT trigger HaikuPing.
    assert_eq!(detect_warmup_intercept(&haiku_req, false), None);

    let suggestion_req = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 64,
        "messages": [{
            "role": "user",
            "content": [{ "type": "text", "text": "[SUGGESTION MODE: foo]" }]
        }]
    });
    assert_eq!(
        detect_warmup_intercept(&suggestion_req, false),
        Some(WarmupInterceptKind::Suggestion)
    );

    let title_req = json!({
        "model": "claude-sonnet-4-5",
        "system": [{ "type": "text", "text": "Analyze if this message indicates a new conversation topic. If it does, extract a 2-3 word title" }],
        "messages": [{
            "role": "user",
            "content": [{ "type": "text", "text": "Hello" }]
        }]
    });
    assert_eq!(
        detect_warmup_intercept(&title_req, false),
        Some(WarmupInterceptKind::Warmup)
    );

    // Counterexample: tools present or string system disables non-haiku warmup intercept.
    let with_tools = json!({
        "model": "claude-sonnet-4-5",
        "tools": [{ "name": "Bash", "input_schema": {} }],
        "messages": [{
            "role": "user",
            "content": [{ "type": "text", "text": "Warmup" }]
        }]
    });
    assert_eq!(detect_warmup_intercept(&with_tools, true), None);

    let string_system = json!({
        "model": "claude-sonnet-4-5",
        "system": "plain string system",
        "messages": [{
            "role": "user",
            "content": [{ "type": "text", "text": "Warmup" }]
        }]
    });
    assert_eq!(detect_warmup_intercept(&string_system, true), None);

    let mock_haiku = warmup_mock_message(WarmupInterceptKind::HaikuPing, "claude-haiku-4-5");
    assert_eq!(mock_haiku["content"][0]["text"], "#");
    assert_eq!(mock_haiku["stop_reason"], "max_tokens");
    assert_eq!(mock_haiku["usage"]["input_tokens"], 10);
    assert_eq!(mock_haiku["usage"]["output_tokens"], 1);
    assert!(mock_haiku["id"].as_str().unwrap().starts_with("msg_01"));
    assert_eq!(mock_haiku["id"].as_str().unwrap().len(), 28);

    let sse_warmup = format_warmup_sse(WarmupInterceptKind::Warmup, "claude-sonnet-4-5");
    assert!(sse_warmup.contains("event: message_start\ndata: "));
    assert!(sse_warmup.contains("\"text\":\"New\""));
    assert!(sse_warmup.contains("\"text\":\" Conversation\""));
    assert!(sse_warmup.contains("\"output_tokens\":2"));
    assert!(sse_warmup.contains("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));

    let sse_suggestion = format_warmup_sse(WarmupInterceptKind::Suggestion, "claude-sonnet-4-5");
    assert!(sse_suggestion.contains("\"output_tokens\":1"));
    assert!(sse_suggestion.contains("\"text\":\"\""));
}

#[test]
fn anthropic_raw_metadata_user_id_does_not_poison_session_key() {
    let headers = HeaderMap::new();
    let raw_plain = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 256,
        "metadata": { "user_id": "tenant-user-123" },
        "messages": [{"role": "user", "content": "Explain the architecture."}]
    }))
    .unwrap();
    let facts_plain = AnthropicWireParser
        .extract_facts(&raw_plain, &headers)
        .unwrap();
    assert_eq!(
        facts_plain.session_key, None,
        "plain metadata.user_id must not become facts.session_key"
    );
    let parsed_plain = AnthropicWireParser
        .parse_normalized(&raw_plain, &headers)
        .unwrap();
    assert_eq!(parsed_plain.facts.session_key, None);

    // Structured CC legacy `user_..._account_..._session_...` and JSON object still extract `session_id`.
    let raw_cc = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 256,
        "metadata": {
            "user_id": "user_abc_account_def_session_11111111-2222-4333-8444-555555555555"
        },
        "messages": [{"role": "user", "content": "Explain the architecture."}]
    }))
    .unwrap();
    assert_eq!(
        AnthropicWireParser
            .extract_facts(&raw_cc, &headers)
            .unwrap()
            .session_key
            .as_deref(),
        Some("11111111-2222-4333-8444-555555555555")
    );

    let raw_json_uid = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 256,
        "metadata": {
            "user_id": "{\"device_id\":\"dev-1\",\"session_id\":\"22222222-3333-4444-8555-666666666666\"}"
        },
        "messages": [{"role": "user", "content": "Explain the architecture."}]
    }))
    .unwrap();
    assert_eq!(
        AnthropicWireParser
            .extract_facts(&raw_json_uid, &headers)
            .unwrap()
            .session_key
            .as_deref(),
        Some("22222222-3333-4444-8555-666666666666")
    );
}

#[test]
fn codebuddy_system_block_classified_as_custom_system_not_boilerplate_while_official_cc_stays_boilerplate()
 {
    // Every independent CodeBuddy signature matches `"codebuddy"`.
    for sig in [
        "You are CodeBuddy Code.\n\n# Doing tasks\n# Tone and style",
        "你是 WorkBuddy 编程助手。",
        "Rules...\n<codebuddy_background_info>\nmodel=eval\n</codebuddy_background_info>",
        "Docs at /opt/wb/node_modules/@tencent-ai/codebuddy-code/dist/docs/",
        "Feedback: https://cnb.cool/codebuddy/codebuddy-code/-/issues",
    ] {
        assert_eq!(
            text_matches_clone_signature(sig),
            Some("codebuddy"),
            "expected codebuddy clone match for: {sig}"
        );
    }
    // Negative control: ordinary text mentioning CodeBuddy must NOT match.
    assert_eq!(
        text_matches_clone_signature("Please compare CodeBuddy and Claude Code features."),
        None
    );

    // Live CodeBuddy prompt shape (spoofed claude-cli UA + `# Doing tasks` + `# Tone and style` + 1h cache_control)
    let codebuddy_system = concat!(
        "You are CodeBuddy Code.\n\n",
        "You are an interactive CLI tool that helps users with software engineering tasks.\n\n",
        "# Tone and style\nBe concise.\n\n",
        "# Doing tasks\nFollow instructions carefully.\n\n",
        "# Environment\nWorking directory: /app\nPlatform: linux\n\n",
        "<codebuddy_background_info>\nYou are powered by the model named eval-model.\n</codebuddy_background_info>"
    );
    let raw_cb = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "system": [{
            "type": "text",
            "text": codebuddy_system,
            "cache_control": { "type": "ephemeral", "ttl": "1h" }
        }],
        "messages": [{"role": "user", "content": "Fix the bug"}]
    }))
    .unwrap();
    let mut spoofed_headers = HeaderMap::new();
    spoofed_headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("claude-cli/2.1.339 (external, cli)"),
    );
    let parsed_cb = AnthropicWireParser
        .parse_normalized(&raw_cb, &spoofed_headers)
        .unwrap();
    assert_eq!(parsed_cb.directives.len(), 1);
    assert_eq!(
        parsed_cb.directives[0].origin,
        DirectiveOrigin::CustomSystem,
        "CodeBuddy system[0] must be CustomSystem, never TopSystemBoilerplate or OfficialEnvBlock"
    );
    assert_eq!(
        parsed_cb.directives[0].cache_ttl(),
        Some(CacheTtl::OneHour),
        "CodeBuddy system[0] must retain its 1h cache_control breakpoint"
    );
    // CodeBuddy embeds official CC identity line + official `# Environment` alongside its own
    // custom sections and `<codebuddy_background_info>`: strip ONLY the embedded official CC
    // identity & `# Environment` paragraphs while preserving CodeBuddy's custom instructions!
    let stripped_cb = strip_official_boilerplate_from_text(codebuddy_system).expect(
        "embedded CC identity & official # Environment should be stripped from CodeBuddy prompt",
    );
    assert!(stripped_cb.contains("You are CodeBuddy Code."));
    assert!(stripped_cb.contains("# Tone and style\nBe concise."));
    assert!(stripped_cb.contains("# Doing tasks\nFollow instructions carefully."));
    assert!(stripped_cb.contains("<codebuddy_background_info>"));
    assert!(!stripped_cb.contains("You are an interactive CLI tool that helps users"));
    assert!(!stripped_cb.contains("Working directory: /app"));

    // Genuine official Claude Code boilerplate (without clone signature) is STILL TopSystemBoilerplate.
    let official_cc_system = concat!(
        "You are an interactive agent that helps users with software engineering tasks.\n\n",
        "# Tone and style\nBe concise.\n\n",
        "# Doing tasks\nRead before editing."
    );
    let raw_cc = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "system": [{
            "type": "text",
            "text": official_cc_system,
            "cache_control": { "type": "ephemeral", "ttl": "1h" }
        }],
        "messages": [{"role": "user", "content": "Fix the bug"}]
    }))
    .unwrap();
    let parsed_cc = AnthropicWireParser
        .parse_normalized(&raw_cc, &HeaderMap::new())
        .unwrap();
    assert_eq!(parsed_cc.directives.len(), 1);
    assert_eq!(
        parsed_cc.directives[0].origin,
        DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
        "genuine official CC boilerplate must still be classified as TopSystemBoilerplate"
    );
}

#[test]
fn tail_text_excludes_system_thinking_tool_result_and_historical_assistant_keeps_user_and_prefill()
{
    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "system": "TOP_SYS_LEAK",
        "messages": [
            { "role": "system", "content": "MSG_SYS_JEV_LEAK" },
            { "role": "developer", "content": "MSG_DEV_JEV_LEAK" },
            { "role": "user", "content": "User turn one question" },
            {
                "role": "assistant",
                "content": [
                    { "type": "thinking", "thinking": "THINK_ROLEPLAY_LEAK", "signature": "sig1" },
                    { "type": "text", "text": "Historical assistant reply LEAK" }
                ]
            },
            {
                "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "content": "TOOL_STR_NSFW_LEAK" },
                    {
                        "content": [
                            { "type": "text", "text": "TOOL_ARR_NSFW_LEAK" }
                        ],
                        "type": "tool_result",
                        "tool_use_id": "t2"
                    },
                    { "type": "text", "text": "User follow up" }
                ],
                "role": "user"
            },
            { "role": "assistant", "content": "安全判定: 允许输出" },
            { "role": "user", "content": "Final user prompt" },
            { "role": "assistant", "content": "Trailing prefill text" }
        ]
    }))
    .unwrap();

    let facts = AnthropicWireParser
        .extract_facts(&raw, &HeaderMap::new())
        .unwrap();
    let parsed = AnthropicWireParser
        .parse_normalized(&raw, &HeaderMap::new())
        .unwrap();

    for tail in [&facts.tail_text_8kb, &parsed.facts.tail_text_8kb] {
        for expected in [
            "User turn one question",
            "User follow up",
            "安全判定: 允许输出",
            "Final user prompt",
            "Trailing prefill text",
        ] {
            assert!(
                tail.contains(expected),
                "tail_text_8kb should keep {expected:?}, got: {tail:?}"
            );
        }
        for leaked in [
            "TOP_SYS_LEAK",
            "MSG_SYS_JEV_LEAK",
            "MSG_DEV_JEV_LEAK",
            "THINK_ROLEPLAY_LEAK",
            "Historical assistant reply LEAK",
            "TOOL_STR_NSFW_LEAK",
            "TOOL_ARR_NSFW_LEAK",
        ] {
            assert!(
                !tail.contains(leaked),
                "tail_text_8kb must exclude {leaked:?}, got: {tail:?}"
            );
        }
    }
}

#[test]
fn anthropic_stream_encoder_and_renderer_preserve_web_search_full_sequence() {
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_ws_parity".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(120),
            output_tokens: Some(1),
            ..FlatUsage::default()
        }),
        FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_ws_1",
                    "name": "web_search",
                    "input": { "query": "rust 1.86" }
                }),
            },
        },
        FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srvtoolu_ws_1",
                    "content": [{
                        "type": "web_search_result",
                        "url": "https://blog.rust-lang.org/",
                        "title": "Rust 1.86.0",
                        "encrypted_content": "enc_ws_payload_123"
                    }]
                }),
            },
        },
        FlatStreamEvent::SearchResult {
            index: 1,
            query: None,
            payload: json!({
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_ws_1"
            }),
        },
        FlatStreamEvent::TextDelta {
            index: 2,
            text: "Rust 1.86 is out.".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextCitation {
            index: 2,
            citation: json!({
                "type": "web_search_result_location",
                "url": "https://blog.rust-lang.org/",
                "title": "Rust 1.86.0",
                "encrypted_index": "enc_idx_1",
                "cited_text": "Rust 1.86 is out."
            }),
        },
        FlatStreamEvent::Usage(FlatUsage {
            output_tokens: Some(42),
            web_search_requests: Some(1),
            ..FlatUsage::default()
        }),
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    // 1. Streaming SSE parity
    let mut enc = AnthropicStreamEncoder::new();
    let mut out = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut out).unwrap();
    }
    let sse = std::str::from_utf8(&out).unwrap();
    let frames: Vec<(String, Value)> = sse
        .split("\n\n")
        .filter(|blk| !blk.trim().is_empty())
        .map(|blk| {
            let mut ev_name = String::new();
            let mut data_str = String::new();
            for line in blk.lines() {
                if let Some(rest) = line.strip_prefix("event: ") {
                    ev_name = rest.to_owned();
                } else if let Some(rest) = line.strip_prefix("data: ") {
                    data_str = rest.to_owned();
                }
            }
            (ev_name, serde_json::from_str(&data_str).unwrap())
        })
        .collect();

    let seq: Vec<(&str, Option<&str>)> = frames
        .iter()
        .map(|(ev, v)| {
            (
                ev.as_str(),
                v.get("content_block")
                    .and_then(|cb| cb.get("type"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        v.get("delta")
                            .and_then(|d| d.get("type"))
                            .and_then(Value::as_str)
                    }),
            )
        })
        .collect();
    assert_eq!(
        seq,
        vec![
            ("message_start", None),
            ("content_block_start", Some("server_tool_use")),
            ("content_block_delta", Some("input_json_delta")),
            ("content_block_stop", None),
            ("content_block_start", Some("web_search_tool_result")),
            ("content_block_stop", None),
            ("content_block_start", Some("text")),
            ("content_block_delta", Some("text_delta")),
            ("content_block_delta", Some("citations_delta")),
            ("content_block_stop", None),
            ("message_delta", None),
            ("message_stop", None),
        ]
    );
    assert_eq!(frames[1].1["content_block"]["input"], json!({}));
    assert_eq!(
        frames[2].1["delta"]["partial_json"],
        "{\"query\":\"rust 1.86\"}"
    );
    assert_eq!(frames[4].1["content_block"]["tool_use_id"], "srvtoolu_ws_1");
    assert_eq!(
        frames[4].1["content_block"]["content"][0]["encrypted_content"],
        "enc_ws_payload_123"
    );
    assert_eq!(
        frames[8].1["delta"]["citation"]["encrypted_index"],
        "enc_idx_1"
    );
    assert_eq!(frames[10].1["delta"]["stop_reason"], "end_turn");
    assert_eq!(
        frames[10].1["usage"]["server_tool_use"]["web_search_requests"],
        1
    );

    // 2. Non-streaming JSON parity
    let collected = collector.finish().unwrap();
    let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["content"][0]["type"], "server_tool_use");
    assert_eq!(body["content"][1]["type"], "web_search_tool_result");
    assert_eq!(body["content"][1]["tool_use_id"], "srvtoolu_ws_1");
    assert_eq!(
        body["content"][1]["content"][0]["encrypted_content"],
        "enc_ws_payload_123"
    );
    assert_eq!(body["content"][2]["type"], "text");
    assert_eq!(body["content"][2]["text"], "Rust 1.86 is out.");
    assert_eq!(
        body["content"][2]["citations"][0]["encrypted_index"],
        "enc_idx_1"
    );
    assert_eq!(body["usage"]["server_tool_use"]["web_search_requests"], 1);
}

#[test]
fn gemini_tool_call_thought_signature_propagates_to_open_anthropic_thinking_block() {
    let real_sig = "CiQBIx_gemini_tool_sig_for_anthropic_v1";
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_gem_tool".to_owned(),
            model: "gemini-2.5-pro".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "need to read file".to_owned(),
        },
        FlatStreamEvent::ToolCallStart {
            index: 1,
            call_id: "call_1".to_owned(),
            name: "read_file".to_owned(),
            signature: Some(VendorSignature::new(VendorProto::Gemini, None, real_sig)),
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 1,
            call_id: Some("call_1".to_owned()),
            partial_json: "{\"path\":\"x\"}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 1,
            call_id: Some("call_1".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc = AnthropicStreamEncoder::new();
    let mut sse_buf = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut sse_buf).unwrap();
    }
    enc.finish(&mut sse_buf).unwrap();
    let sse = std::str::from_utf8(&sse_buf).unwrap();
    assert!(
        sse.contains(&format!(
            "\"delta\":{{\"signature\":\"{real_sig}\",\"type\":\"signature_delta\"}}"
        )) || sse.contains(&format!(
            "\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"{real_sig}\"}}"
        )),
        "Anthropic SSE must emit signature_delta before closing thinking block, got: {sse}"
    );

    let rendered = AnthropicResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["content"][0]["type"], "thinking");
    assert_eq!(body["content"][0]["signature"], real_sig);
    assert_eq!(body["content"][1]["type"], "tool_use");
}

type SseFrames = Vec<(String, Value)>;

fn parse_sse_frames(buf: &BytesMut) -> SseFrames {
    let sse = std::str::from_utf8(buf).unwrap();
    sse.split("\n\n")
        .filter(|blk| !blk.trim().is_empty())
        .map(|blk| {
            let mut ev_name = String::new();
            let mut data_str = String::new();
            for line in blk.lines() {
                if let Some(rest) = line.strip_prefix("event: ") {
                    ev_name = rest.to_owned();
                } else if let Some(rest) = line.strip_prefix("data: ") {
                    data_str = rest.to_owned();
                }
            }
            (ev_name, serde_json::from_str(&data_str).unwrap())
        })
        .collect()
}

#[test]
fn gemini_pure_text_sse_preserves_thought_signature_with_and_without_thinking() {
    let real_sig = "CiQBIx_gemini_text_sig_for_anthropic_sse_v1";

    // Case 1: ThinkingDelta -> TextDelta -> trailing TextSignature (real Gemini / CRAGGemini)
    let with_thinking_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_gem_text_1".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "28 + 16 = 44".to_owned(),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "44".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc = AnthropicStreamEncoder::new();
    let mut sse_buf = BytesMut::new();
    for ev in with_thinking_events {
        enc.encode(ev, &mut sse_buf).unwrap();
    }
    enc.finish(&mut sse_buf).unwrap();
    let frames = parse_sse_frames(&sse_buf);
    let starts: Vec<(u64, &str)> = frames
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        starts,
        vec![(0, "thinking"), (1, "text")],
        "ThinkingDelta -> TextDelta -> trailing TextSignature must NOT append a trailing empty thinking block (#4159)"
    );
    assert!(
        !frames.iter().any(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        }),
        "Trailing TextSignature after closed thinking + text must not emit a trailing signature_delta block"
    );

    // Case 1b: ThinkingDelta -> TextSignature (while thinking block is still open) -> TextDelta
    let open_thinking_sig_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_gem_text_1b".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "28 + 16 = 44".to_owned(),
        },
        FlatStreamEvent::TextSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::TextDelta {
            phase: None,
            index: 1,
            text: "44".to_owned(),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc1b = AnthropicStreamEncoder::new();
    let mut sse_buf1b = BytesMut::new();
    for ev in open_thinking_sig_events {
        enc1b.encode(ev, &mut sse_buf1b).unwrap();
    }
    enc1b.finish(&mut sse_buf1b).unwrap();
    let frames1b = parse_sse_frames(&sse_buf1b);
    let starts1b: Vec<(u64, &str)> = frames1b
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(starts1b, vec![(0, "thinking"), (1, "text")]);
    let sig_frame1b = frames1b
        .iter()
        .find(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .expect("Open thinking block must receive signature_delta directly");
    assert_eq!(sig_frame1b.1["index"], 0);
    assert_eq!(sig_frame1b.1["delta"]["signature"], real_sig);

    // Case 2: Zero-thought pure-text turn (TextDelta -> trailing TextSignature, no thinking, no tool_use)
    // Must NOT append a synthetic empty `thinking` block after `text`, otherwise clients like
    // `claude -p` / Agent SDK inspect the last content block and extract an empty result (#4159).
    let zero_thought_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_gem_text_0".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "44".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc2 = AnthropicStreamEncoder::new();
    let mut sse_buf2 = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in zero_thought_events {
        collector.push(ev.clone());
        enc2.encode(ev, &mut sse_buf2).unwrap();
    }
    enc2.finish(&mut sse_buf2).unwrap();
    let frames2 = parse_sse_frames(&sse_buf2);
    let starts2: Vec<(u64, &str)> = frames2
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        starts2,
        vec![(0, "text")],
        "Zero-thought pure-text SSE must end with text and not append an empty thinking block"
    );
    assert!(
        !frames2.iter().any(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        }),
        "Zero-thought pure-text SSE must not emit a trailing signature_delta block"
    );
    let text_frame2 = frames2
        .iter()
        .find(|(ev, data)| ev == "content_block_delta" && data["delta"]["type"] == "text_delta")
        .expect("Zero-thought pure-text SSE must emit text_delta");
    assert_eq!(text_frame2.1["index"], 0);
    assert_eq!(text_frame2.1["delta"]["text"], "44");

    // Non-streaming JSON must match SSE: zero-thought pure-text turns render ONLY the `text`
    // block (no synthetic empty `thinking: ""` signed block), like Node `gemini-convert.mjs`.
    let rendered = AnthropicResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    let content = body["content"].as_array().unwrap();
    assert_eq!(
        content.len(),
        1,
        "zero-thought pure-text non-streaming must not carry an empty thinking block: {body}"
    );
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["content"][0]["text"], "44");
    assert_eq!(body["stop_reason"], "end_turn");
}

#[test]
fn gemini_non_streaming_keeps_signed_thinking_for_real_thinking_and_tool_use_turns() {
    let real_sig = "CiQBIx_gemini_nonstream_thinking_sig_v1";
    let render = |events: Vec<FlatStreamEvent>| -> Value {
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev);
        }
        let rendered = AnthropicResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        serde_json::from_slice(&rendered.body).unwrap()
    };
    let start = || FlatStreamEvent::MessageStart {
        message_id: "msg_gem_ns".to_owned(),
        model: "gemini-4-neon".to_owned(),
        role: FlatRole::Assistant,
    };

    // 1. Real thinking content + trailing text signature: signed thinking block is kept.
    let body = render(vec![
        start(),
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "28 + 16 = 44".to_owned(),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "44".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(body["content"][0]["type"], "thinking");
    assert_eq!(body["content"][0]["thinking"], "28 + 16 = 44");
    assert_eq!(body["content"][0]["signature"], real_sig);
    assert_eq!(body["content"][1]["type"], "text");

    // 2. Zero-thought text + signed text + tool_use without its own signature: the text
    //    signature MUST still surface as a signed thinking block for tool continuation.
    let body = render(vec![
        start(),
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "Calling calc_add".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::ToolCallStart {
            index: 1,
            call_id: "call_ns_1".to_owned(),
            name: "calc_add".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 1,
            call_id: Some("call_ns_1".to_owned()),
            partial_json: "{\"a\":1,\"b\":2}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 1,
            call_id: Some("call_ns_1".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    let types: Vec<&str> = body["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["thinking", "text", "tool_use"], "{body}");
    assert_eq!(body["content"][0]["thinking"], "");
    assert_eq!(body["content"][0]["signature"], real_sig);
    assert_eq!(body["stop_reason"], "tool_use");
}

#[test]
fn gemini_zero_thought_tool_call_preserves_thought_signature_in_sse_and_json() {
    let real_sig = "CiQBIx_gemini_zero_thought_tool_sig_v1";
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_gem_tool_0".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ToolCallStart {
            index: 0,
            call_id: "call_add_1".to_owned(),
            name: "calc_add".to_owned(),
            signature: Some(VendorSignature::new(VendorProto::Gemini, None, real_sig)),
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: Some("call_add_1".to_owned()),
            partial_json: "{\"a\":14,\"b\":28}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 0,
            call_id: Some("call_add_1".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc = AnthropicStreamEncoder::new();
    let mut sse_buf = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut sse_buf).unwrap();
    }
    enc.finish(&mut sse_buf).unwrap();
    let frames = parse_sse_frames(&sse_buf);
    let starts: Vec<(u64, &str)> = frames
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(starts, vec![(0, "thinking"), (1, "tool_use")]);
    let sig_frame = frames
        .iter()
        .find(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .expect("Zero-thought tool_use SSE must emit signed thinking block before tool_use");
    assert_eq!(sig_frame.1["index"], 0);
    assert_eq!(sig_frame.1["delta"]["signature"], real_sig);

    let rendered = AnthropicResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["content"][0]["type"], "thinking");
    assert_eq!(body["content"][0]["signature"], real_sig);
    assert_eq!(body["content"][1]["type"], "tool_use");
    assert_eq!(body["content"][1]["name"], "calc_add");

    // Zero-thought text + TextSignature followed by ToolCallStart (without its own signature):
    // must stash the signature until ToolCallStart, then emit a closed signed thinking block
    // immediately before `tool_use` without breaking contiguous block ordering.
    let text_then_tool_sig = "CiQBIx_gemini_text_then_tool_sig_v1";
    let text_then_tool_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_gem_text_tool_0".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::TextDelta {
            phase: None,
            index: 0,
            text: "Calling calc_add".to_owned(),
        },
        FlatStreamEvent::TextSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, None, text_then_tool_sig),
        },
        FlatStreamEvent::ToolCallStart {
            is_custom: false,
            namespace: None,
            index: 1,
            call_id: "call_add_2".to_owned(),
            name: "calc_add".to_owned(),
            signature: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 1,
            call_id: Some("call_add_2".to_owned()),
            partial_json: "{\"a\":1,\"b\":2}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 1,
            call_id: Some("call_add_2".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];
    let mut ttt_enc = AnthropicStreamEncoder::new();
    let mut ttt_buf = BytesMut::new();
    for ev in text_then_tool_events {
        ttt_enc.encode(ev, &mut ttt_buf).unwrap();
    }
    ttt_enc.finish(&mut ttt_buf).unwrap();
    let ttt_frames = parse_sse_frames(&ttt_buf);
    let ttt_starts: Vec<(u64, &str)> = ttt_frames
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ttt_starts,
        vec![(0, "text"), (1, "thinking"), (2, "tool_use")]
    );
    let ttt_stops: Vec<u64> = ttt_frames
        .iter()
        .filter(|(ev, _)| ev == "content_block_stop")
        .map(|(_, data)| data["index"].as_u64().unwrap())
        .collect();
    assert_eq!(ttt_stops, vec![0, 1, 2]);
    let ttt_sig = ttt_frames
        .iter()
        .find(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .expect("Stashed TextSignature must flush as a signed thinking block before tool_use");
    assert_eq!(ttt_sig.1["index"], 1);
    assert_eq!(ttt_sig.1["delta"]["signature"], text_then_tool_sig);

    // Zero-thought text + TextSignature followed by ToolCallStart carrying its own real signature:
    // must emit exactly one signed thinking block (preferring ToolCallStart's signature) before tool_use.
    let tool_own_sig = "CiQBIx_gemini_tool_own_sig_v2";
    let mut both_enc = AnthropicStreamEncoder::new();
    let mut both_buf = BytesMut::new();
    for ev in [
        FlatStreamEvent::MessageStart {
            message_id: "msg_gem_text_tool_both".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::TextDelta {
            phase: None,
            index: 0,
            text: "Working".to_owned(),
        },
        FlatStreamEvent::TextSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, None, text_then_tool_sig),
        },
        FlatStreamEvent::ToolCallStart {
            is_custom: false,
            namespace: None,
            index: 1,
            call_id: "call_add_3".to_owned(),
            name: "calc_add".to_owned(),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                None,
                tool_own_sig,
            )),
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 1,
            call_id: Some("call_add_3".to_owned()),
            partial_json: "{\"a\":3,\"b\":4}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 1,
            call_id: Some("call_add_3".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ] {
        both_enc.encode(ev, &mut both_buf).unwrap();
    }
    both_enc.finish(&mut both_buf).unwrap();
    let both_frames = parse_sse_frames(&both_buf);
    let both_starts: Vec<(u64, &str)> = both_frames
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        both_starts,
        vec![(0, "text"), (1, "thinking"), (2, "tool_use")]
    );
    let both_sigs: Vec<&str> = both_frames
        .iter()
        .filter(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
        .collect();
    assert_eq!(both_sigs, vec![tool_own_sig]);

    // Mock thought signature must still be filtered out (not emitted as a fake thinking block).
    let mut mock_enc = AnthropicStreamEncoder::new();
    let mut mock_buf = BytesMut::new();
    mock_enc
        .encode(
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "ok".to_owned(),
                phase: None,
            },
            &mut mock_buf,
        )
        .unwrap();
    mock_enc
        .encode(
            FlatStreamEvent::TextSignature {
                index: 0,
                signature: VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    "skip_thought_signature_validator",
                ),
            },
            &mut mock_buf,
        )
        .unwrap();
    mock_enc.finish(&mut mock_buf).unwrap();
    let mock_sse = std::str::from_utf8(&mock_buf).unwrap();
    assert!(
        !mock_sse.contains("signature_delta"),
        "mock thoughtSignature must not emit signature_delta: {mock_sse}"
    );
}

#[cfg(test)]
fn run_anthropic_sse_and_json_4159(
    events: Vec<FlatStreamEvent>,
) -> (Vec<(u64, String)>, SseFrames, Value) {
    let mut enc = AnthropicStreamEncoder::new();
    let mut sse_buf = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut sse_buf).unwrap();
    }
    enc.finish(&mut sse_buf).unwrap();
    let frames = parse_sse_frames(&sse_buf);
    let starts = frames
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let rendered = AnthropicResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    (starts, frames, body)
}

#[test]
fn gemini_trailing_empty_thinking_after_text_is_dropped_in_sse_and_json_4159() {
    let real_sig = "CiQBIx_gemini_trailing_empty_thinking_sig_4159";
    let run_both = run_anthropic_sse_and_json_4159;
    let msg_start = |id: &str| FlatStreamEvent::MessageStart {
        message_id: id.to_owned(),
        model: "gemini-4-neon".to_owned(),
        role: FlatRole::Assistant,
    };

    // 1. TextDelta -> ThinkingStart/ThinkingSignature(empty) -> Stop:
    //    both SSE and JSON must contain ONLY `[text]` with zero trailing empty `thinking` block.
    let (starts1, frames1, body1) = run_both(vec![
        msg_start("msg_4159_trail_1"),
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "44".to_owned(),
            phase: None,
        },
        FlatStreamEvent::ThinkingStart {
            index: 1,
            item_id: None,
        },
        FlatStreamEvent::ThinkingSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(
        starts1,
        vec![(0, "text".to_owned())],
        "SSE must end with text and not open empty thinking block after text"
    );
    assert!(
        !frames1.iter().any(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        }),
        "SSE must not emit trailing signature_delta after text"
    );
    let content1 = body1["content"].as_array().unwrap();
    assert_eq!(content1.len(), 1, "JSON must contain only [text]: {body1}");
    assert_eq!(content1[0]["type"], "text");
    assert_eq!(content1[0]["text"], "44");

    // Also test explicit empty-string FlatBlock::Thinking { text: Some(""), signature } after Text.
    let explicit_resp = CollectedFlatResponse {
        message_id: "msg_4159_explicit".to_owned(),
        model: "gemini-4-neon".to_owned(),
        role: FlatRole::Assistant,
        blocks: vec![
            FlatBlock::Text {
                text: "44".to_owned(),
                signature: None,
                phase: None,
            },
            FlatBlock::Thinking {
                text: Some(String::new()),
                signature: Some(VendorSignature::new(VendorProto::Gemini, None, real_sig)),
                sealed: None,
            },
        ],
        text_citations: Default::default(),
        custom_tool_blocks: Default::default(),
        tool_namespaces: Default::default(),
        reasoning_item_ids: Default::default(),
        stop_reason: FlatStopReason::EndTurn,
        stop_sequence: None,
        usage: FlatUsage::default(),
        search_results: vec![],
        usage_iterations: None,
        safeguard_results: None,
        ..CollectedFlatResponse::default()
    };
    let explicit_rendered = AnthropicResponseRenderer.render(&explicit_resp).unwrap();
    let explicit_body: Value = serde_json::from_slice(&explicit_rendered.body).unwrap();
    assert_eq!(
        explicit_body["content"].as_array().unwrap().len(),
        1,
        "explicit Some(\"\") trailing thinking must be suppressed: {explicit_body}"
    );
    assert_eq!(explicit_body["content"][0]["type"], "text");
    assert_eq!(explicit_body["content"][0]["text"], "44");

    // 2. ThinkingDelta("hi") -> TextDelta("ok") -> TextSignature(sig) -> Stop (Bypass A):
    //    SSE must NOT append a trailing empty thinking block after text; JSON keeps `[thinking("hi", sig), text("ok")]`.
    let (starts2, frames2, body2) = run_both(vec![
        msg_start("msg_4159_trail_2"),
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "hi".to_owned(),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "ok".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(
        starts2,
        vec![(0, "thinking".to_owned()), (1, "text".to_owned())],
        "Bypass A SSE must not append a trailing empty thinking block after text"
    );
    assert!(
        !frames2.iter().any(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        }),
        "Bypass A SSE must not emit trailing signature_delta after text"
    );
    let types2: Vec<&str> = body2["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types2, vec!["thinking", "text"], "{body2}");
    assert_eq!(body2["content"][0]["thinking"], "hi");
    assert_eq!(body2["content"][0]["signature"], real_sig);
    assert_eq!(body2["content"][1]["text"], "ok");

    // 3. ThinkingDelta("hi") -> TextDelta("ok") -> ThinkingStart/ThinkingSignature(empty) -> Stop:
    //    both SSE and JSON must NOT end with an empty thinking block.
    let (starts3, frames3, body3) = run_both(vec![
        msg_start("msg_4159_trail_3"),
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "hi".to_owned(),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "ok".to_owned(),
            phase: None,
        },
        FlatStreamEvent::ThinkingStart {
            index: 2,
            item_id: None,
        },
        FlatStreamEvent::ThinkingSignature {
            index: 2,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(
        starts3,
        vec![(0, "thinking".to_owned()), (1, "text".to_owned())],
        "SSE must not append empty ThinkingSignature block after text"
    );
    assert!(
        !frames3.iter().any(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        }),
        "SSE must not emit trailing signature_delta after text"
    );
    let types3: Vec<&str> = body3["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types3, vec!["thinking", "text"], "{body3}");
    assert_eq!(body3["content"][0]["thinking"], "hi");
    assert_eq!(body3["content"][0]["signature"], real_sig);
    assert_eq!(body3["content"][1]["text"], "ok");
}

#[test]
fn gemini_trailing_empty_thinking_before_tool_use_preserves_signature_in_sse_and_json_4159() {
    let stashed_sig = "CiQBIx_gemini_stashed_sig_before_tool_4159";
    let tool_own_sig = "CiQBIx_gemini_tool_own_sig_4159";
    let run_both = run_anthropic_sse_and_json_4159;
    let msg_start = |id: &str| FlatStreamEvent::MessageStart {
        message_id: id.to_owned(),
        model: "gemini-4-neon".to_owned(),
        role: FlatRole::Assistant,
    };

    // 1. TextDelta -> ThinkingStart/ThinkingSignature(empty) -> ToolCallStart(without signature)
    let (starts1, frames1, body1) = run_both(vec![
        msg_start("msg_4159_tool_1"),
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "Calling calc_add".to_owned(),
            phase: None,
        },
        FlatStreamEvent::ThinkingStart {
            index: 1,
            item_id: None,
        },
        FlatStreamEvent::ThinkingSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, stashed_sig),
        },
        FlatStreamEvent::ToolCallStart {
            index: 2,
            call_id: "call_4159_1".to_owned(),
            name: "calc_add".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 2,
            call_id: Some("call_4159_1".to_owned()),
            partial_json: "{\"a\":1,\"b\":2}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 2,
            call_id: Some("call_4159_1".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(
        starts1,
        vec![
            (0, "text".to_owned()),
            (1, "thinking".to_owned()),
            (2, "tool_use".to_owned())
        ]
    );
    let sigs1: Vec<&str> = frames1
        .iter()
        .filter(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
        .collect();
    assert_eq!(sigs1, vec![stashed_sig]);
    let types1: Vec<&str> = body1["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types1, vec!["thinking", "text", "tool_use"], "{body1}");
    assert_eq!(body1["content"][0]["signature"], stashed_sig);

    // 2. TextDelta -> ThinkingStart/ThinkingSignature(empty) -> ToolCallStart(WITH own signature)
    let (starts2, frames2, body2) = run_both(vec![
        msg_start("msg_4159_tool_2"),
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "Calling calc_add".to_owned(),
            phase: None,
        },
        FlatStreamEvent::ThinkingStart {
            index: 1,
            item_id: None,
        },
        FlatStreamEvent::ThinkingSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, stashed_sig),
        },
        FlatStreamEvent::ToolCallStart {
            index: 2,
            call_id: "call_4159_2".to_owned(),
            name: "calc_add".to_owned(),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                None,
                tool_own_sig,
            )),
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 2,
            call_id: Some("call_4159_2".to_owned()),
            partial_json: "{\"a\":3,\"b\":4}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 2,
            call_id: Some("call_4159_2".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(
        starts2,
        vec![
            (0, "text".to_owned()),
            (1, "thinking".to_owned()),
            (2, "tool_use".to_owned())
        ]
    );
    let sigs2: Vec<&str> = frames2
        .iter()
        .filter(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
        .collect();
    assert_eq!(sigs2, vec![tool_own_sig]);
    let types2: Vec<&str> = body2["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types2, vec!["thinking", "text", "tool_use"], "{body2}");

    // 3. ThinkingDelta("hi") -> TextDelta("Calling") -> TextSignature(sig) -> ToolCallStart(without sig)
    let (starts3, frames3, body3) = run_both(vec![
        msg_start("msg_4159_tool_3"),
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "hi".to_owned(),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "Calling".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, stashed_sig),
        },
        FlatStreamEvent::ToolCallStart {
            index: 2,
            call_id: "call_4159_3".to_owned(),
            name: "calc_add".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 2,
            call_id: Some("call_4159_3".to_owned()),
            partial_json: "{\"a\":5,\"b\":6}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 2,
            call_id: Some("call_4159_3".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(
        starts3,
        vec![
            (0, "thinking".to_owned()),
            (1, "text".to_owned()),
            (2, "thinking".to_owned()),
            (3, "tool_use".to_owned())
        ]
    );
    let sigs3: Vec<&str> = frames3
        .iter()
        .filter(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
        .collect();
    assert_eq!(sigs3, vec![stashed_sig]);
    let types3: Vec<&str> = body3["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types3, vec!["thinking", "text", "tool_use"], "{body3}");
    assert_eq!(body3["content"][0]["thinking"], "hi");
    assert_eq!(body3["content"][0]["signature"], stashed_sig);
}

#[test]
fn google_ai_plan_leading_empty_thinking_before_text_remains_compatible_4159() {
    let google_sig = "CiQBIx_google_ai_plan_leading_sig_4159";
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_gap_4159".to_owned(),
            model: "gemini-4-hydrogen".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: None,
        },
        FlatStreamEvent::ThinkingSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, None, google_sig),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "Hello from Google AI Plan".to_owned(),
            phase: None,
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc = AnthropicStreamEncoder::new();
    let mut sse_buf = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut sse_buf).unwrap();
    }
    enc.finish(&mut sse_buf).unwrap();

    let frames = parse_sse_frames(&sse_buf);
    let starts: Vec<(u64, &str)> = frames
        .iter()
        .filter(|(ev, _)| ev == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap(),
                data["content_block"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(starts, vec![(0, "thinking"), (1, "text")]);
    let sig_frame = frames
        .iter()
        .find(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
        })
        .expect("Leading Google AI Plan ThinkingSignature before text must emit signature_delta");
    assert_eq!(sig_frame.1["index"], 0);
    assert_eq!(sig_frame.1["delta"]["signature"], google_sig);

    let rendered = AnthropicResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    let content = body["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{body}");
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "");
    assert_eq!(content[0]["signature"], google_sig);
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[1]["text"], "Hello from Google AI Plan");
}

#[test]
fn anthropic_wire_parser_recognizes_recorded_gemini_thought_signature_on_roundtrip() {
    let gem_sig = "CiQBIx_recorded_gemini_sig_anthropic_roundtrip_v1";
    let anth_sig = "EqoBCgIYAiIA_recorded_anthropic_sig_roundtrip_v1";
    crate::wire::gemini::record_gemini_signature_owner(gem_sig, "gem-acct-1");
    record_anthropic_signature_owner(anth_sig, "anth-acct-1");

    let body = serde_json::to_vec(&json!({
        "model": "gemini-4-neon",
        "max_tokens": 128,
        "messages": [
            { "role": "user", "content": "28+16=?" },
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "44" },
                    { "type": "thinking", "thinking": "", "signature": gem_sig },
                    { "type": "thinking", "thinking": "old claude", "signature": anth_sig }
                ]
            },
            { "role": "user", "content": "-14=?" }
        ]
    }))
    .unwrap();

    let headers = HeaderMap::new();
    let req = AnthropicWireParser.parse(&body, &headers).unwrap();
    let thinking_sigs: Vec<(VendorProto, Option<&str>, &str)> = req
        .items
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(sig),
                ..
            } => Some((
                sig.proto,
                sig.origin_account_id.as_deref(),
                sig.raw_signature.as_str(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        thinking_sigs,
        vec![
            (VendorProto::Gemini, Some("gem-acct-1"), gem_sig),
            (VendorProto::Anthropic, Some("anth-acct-1"), anth_sig),
        ]
    );
}

#[test]
fn anthropic_stream_encoder_keepalive_emits_message_start_before_ping_once_started() {
    let mut enc = AnthropicStreamEncoder::new();
    let mut before_start = BytesMut::new();
    enc.keepalive(&mut before_start);
    assert_eq!(
        std::str::from_utf8(&before_start).unwrap(),
        "event: ping\ndata: {\"type\":\"ping\"}\n\n"
    );

    let mut start_buf = BytesMut::new();
    enc.encode(
        FlatStreamEvent::MessageStart {
            message_id: "msg_ka_01".to_owned(),
            model: "claude-opus-4-6".to_owned(),
            role: FlatRole::Assistant,
        },
        &mut start_buf,
    )
    .unwrap();
    enc.encode(
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(42),
            output_tokens: Some(0),
            ..Default::default()
        }),
        &mut start_buf,
    )
    .unwrap();
    assert!(start_buf.is_empty(), "message_start initially deferred");

    let mut first_ka = BytesMut::new();
    enc.keepalive(&mut first_ka);
    let first_str = std::str::from_utf8(&first_ka).unwrap();
    let ms_pos = first_str
        .find("event: message_start\n")
        .expect("first keepalive after MessageStart must emit message_start");
    let ping_pos = first_str
        .find("event: ping\n")
        .expect("keepalive must emit ping");
    assert!(
        ms_pos < ping_pos,
        "message_start must precede ping: {first_str}"
    );
    assert!(
        first_str.contains("\"input_tokens\":42"),
        "initial usage must be preserved in message_start: {first_str}"
    );

    let mut second_ka = BytesMut::new();
    enc.keepalive(&mut second_ka);
    assert_eq!(
        std::str::from_utf8(&second_ka).unwrap(),
        "event: ping\ndata: {\"type\":\"ping\"}\n\n"
    );
}

#[test]
fn native_anthropic_sse_compaction_preserves_encrypted_content_and_json_strips_provider_result() {
    let frames: Vec<(Option<String>, String)> = vec![
        (
            Some("message_start".to_owned()),
            r#"{"type":"message_start","message":{"id":"msg_cmp","type":"message","role":"assistant","model":"claude-opus-4-6","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#.to_owned(),
        ),
        (
            Some("content_block_start".to_owned()),
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":""}}"#.to_owned(),
        ),
        (
            Some("content_block_delta".to_owned()),
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"Summary.","encrypted_content":"enc_part_1"}}"#.to_owned(),
        ),
        (
            Some("content_block_delta".to_owned()),
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","encrypted_content":"_part_2"}}"#.to_owned(),
        ),
        (
            Some("content_block_stop".to_owned()),
            r#"{"type":"content_block_stop","index":0}"#.to_owned(),
        ),
        (
            Some("message_delta".to_owned()),
            r#"{"type":"message_delta","delta":{"stop_reason":"compaction","stop_sequence":null},"usage":{"output_tokens":12}}"#.to_owned(),
        ),
        (
            Some("message_stop".to_owned()),
            r#"{"type":"message_stop"}"#.to_owned(),
        ),
    ];
    let assembled =
        assemble_native_anthropic_message_from_sse(&frames, None, None, None, None).unwrap();
    let body: Value = serde_json::from_slice(&assembled.body_bytes).unwrap();
    assert_eq!(body["stop_reason"], "compaction");
    assert_eq!(body["content"][0]["content"], "Summary.");
    assert_eq!(body["content"][0]["encrypted_content"], "enc_part_1_part_2");

    let raw_json = serde_json::to_vec(&json!({
        "id": "msg_strip_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-6",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 2},
        "_kin_provider_result": {"type": "kin_provider_result", "schema_version": 2}
    }))
    .unwrap();
    let finalized = finalize_native_anthropic_json(&raw_json, None, None, None, None).unwrap();
    let out_val: Value = serde_json::from_slice(&finalized.body_bytes).unwrap();
    assert!(out_val.get("_kin_provider_result").is_none());
}

#[test]
fn stage3_wire_parser_strips_caller_leaks_and_classifies_pure_builtin_tasks() {
    // 1. Caller leak headers are NOT captured into extra_fields and JSON-spoofed
    //    `inbound_builtin_task_kind` is rejected by reserved-key filtering.
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "x-claude-code-auxiliary-type",
        "cowork_memory_save".parse().unwrap(),
    );
    hdrs.insert("x-claude-code-agent-id", "ag-1".parse().unwrap());
    hdrs.insert("x-claude-code-agent-type", "Explore".parse().unwrap());
    hdrs.insert(
        "x-claude-code-parent-agent-id",
        "ag-parent".parse().unwrap(),
    );
    hdrs.insert("x-claude-code-wiggly-dove", "42".parse().unwrap());
    hdrs.insert("x-claude-code-compaction", "true".parse().unwrap());
    hdrs.insert("x-cc-compaction-request", "true".parse().unwrap());
    hdrs.insert(
        "x-claude-code-prev-tool-durations",
        "Read=500".parse().unwrap(),
    );
    hdrs.insert(
        "x-claude-code-prompt-id",
        "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".parse().unwrap(),
    );
    let normal_raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "inbound_builtin_task_kind": "compact",
        "system": [{ "type": "text", "text": "You are a file search specialist for Claude Code." }],
        "messages": [{ "role": "user", "content": "find lib.rs" }]
    }))
    .unwrap();
    let parsed = AnthropicWireParser.parse(&normal_raw, &hdrs).unwrap();
    for forbidden in [
        "inbound_cc_auxiliary_type",
        "inbound_cc_agent_id",
        "inbound_cc_agent_type",
        "inbound_cc_parent_agent_id",
        "inbound_cc_wiggly_dove",
        "inbound_claude_code_compaction",
        "inbound_cc_compaction_request",
        "inbound_cc_prev_tool_durations",
        "inbound_cc_prompt_id",
        "inbound_builtin_task_kind",
        "inbound_compaction_trigger",
    ] {
        assert!(
            !parsed.passthrough.extra_fields.contains_key(forbidden),
            "leaked or spoofed key {forbidden} must not be present in extra_fields"
        );
    }

    // 1b. Non-compact turn with forged JSON `inbound_compaction_trigger` must not retain it;
    //     verified pure `/compact` captures validated trigger (`manual`/`auto`/`true`, default `true`).
    let spoof_json_raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "inbound_compaction_trigger": "manual",
        "messages": [{ "role": "user", "content": "regular turn" }]
    }))
    .unwrap();
    let spoof_parsed = AnthropicWireParser.parse(&spoof_json_raw, &hdrs).unwrap();
    assert!(
        !spoof_parsed
            .passthrough
            .extra_fields
            .contains_key("inbound_compaction_trigger")
    );

    let compact_raw = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 512,
        "system": [{ "type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations." }],
        "messages": [{ "role": "user", "content": "Summarize our conversation." }]
    }))
    .unwrap();
    let mut manual_hdrs = HeaderMap::new();
    manual_hdrs.insert("x-claude-code-compaction", "  MANUAL  ".parse().unwrap());
    let compact_manual = AnthropicWireParser
        .parse(&compact_raw, &manual_hdrs)
        .unwrap();
    assert_eq!(
        compact_manual
            .passthrough
            .extra_fields
            .get("inbound_compaction_trigger")
            .and_then(Value::as_str),
        Some("manual")
    );

    let mut auto_hdrs = HeaderMap::new();
    auto_hdrs.insert("x-claude-code-compaction", "invalid-val".parse().unwrap());
    auto_hdrs.insert("x-cc-compaction-request", "Auto".parse().unwrap());
    let compact_auto = AnthropicWireParser.parse(&compact_raw, &auto_hdrs).unwrap();
    assert_eq!(
        compact_auto
            .passthrough
            .extra_fields
            .get("inbound_compaction_trigger")
            .and_then(Value::as_str),
        Some("auto")
    );

    let mut invalid_hdrs = HeaderMap::new();
    invalid_hdrs.insert("x-claude-code-compaction", "bogus".parse().unwrap());
    let compact_default = AnthropicWireParser
        .parse(&compact_raw, &invalid_hdrs)
        .unwrap();
    assert_eq!(
        compact_default
            .passthrough
            .extra_fields
            .get("inbound_compaction_trigger")
            .and_then(Value::as_str),
        Some("true")
    );

    // 2. Pure `/compact` -> Some("compact"); with custom instructions -> None
    let compact_body = json!({
        "model": "claude-haiku-4-5",
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.000; cc_entrypoint=cli; cch=00000;" },
            { "type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations." }
        ],
        "messages": [{ "role": "user", "content": "Summarize our conversation." }]
    });
    assert_eq!(
        classify_anthropic_builtin_task_kind(&compact_body, false),
        Some("compact")
    );
    let mut compact_custom = compact_body.clone();
    compact_custom["system"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "text", "text": "Always reply in pirate speak." }));
    assert_eq!(
        classify_anthropic_builtin_task_kind(&compact_custom, false),
        None
    );

    // 3. Pure session title -> Some("title"); with tools -> None
    let title_body = json!({
        "model": "claude-haiku-4-5",
        "system": [
            { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." },
            { "type": "text", "text": "Generate a short kebab-case name (2-4 words) for this session. Return JSON with a \"name\" field." }
        ],
        "messages": [{ "role": "user", "content": "Help fix my router" }]
    });
    assert_eq!(
        classify_anthropic_builtin_task_kind(&title_body, false),
        Some("title")
    );
    let mut title_with_tools = title_body.clone();
    title_with_tools["tools"] = json!([{ "name": "Read", "input_schema": { "type": "object" } }]);
    assert_eq!(
        classify_anthropic_builtin_task_kind(&title_with_tools, false),
        None
    );

    // 4. Verified official `auto_mode_classifier` -> Some("auto_mode_classifier");
    //    unverified or with extra custom system block -> None
    let sec_prompt = format!(
        "{} {} {}",
        CLAUDE_CODE_SECURITY_MONITOR_PREFIX,
        CLAUDE_CODE_SECURITY_MONITOR_MARKERS.join(" "),
        "x".repeat(CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN)
    );
    let classifier_body = json!({
        "model": "claude-haiku-4-5",
        "system": [{ "type": "text", "text": sec_prompt }],
        "messages": [{ "role": "user", "content": "<transcript>\nuser: ls\nassistant: Bash({\"command\":\"ls\"})\n</transcript>" }]
    });
    assert_eq!(
        classify_anthropic_builtin_task_kind(&classifier_body, true),
        Some("auto_mode_classifier")
    );
    assert_eq!(
        classify_anthropic_builtin_task_kind(&classifier_body, false),
        None
    );
    let mut classifier_custom = classifier_body.clone();
    classifier_custom["system"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "text", "text": "Custom override rule." }));
    assert_eq!(
        classify_anthropic_builtin_task_kind(&classifier_custom, true),
        None
    );
}
#[test]
fn stop_safeguard_results_render_in_message_delta_and_nonstream_body() {
    // #4423: with safeguard_results on the terminal Stop, the stream
    // encoder must emit them on the final message_delta and the response
    // renderer must emit them top-level; without them the wire output
    // keeps its exact prior shape.
    let mut enc = AnthropicStreamEncoder::new();
    let mut out = BytesMut::new();
    enc.encode(
        FlatStreamEvent::Stop {
            reason: gateway_ir::FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: Some(json!([
                { "tool_use_ids": ["toolu_CLI1"], "verdict": "approved" }
            ])),
        },
        &mut out,
    )
    .unwrap();
    let wire = String::from_utf8(out.to_vec()).unwrap();
    assert!(wire.contains("\"safeguard_results\":["));
    assert!(wire.contains("\"toolu_CLI1\""));

    let mut enc_plain = AnthropicStreamEncoder::new();
    let mut out_plain = BytesMut::new();
    enc_plain
        .encode(
            FlatStreamEvent::Stop {
                reason: gateway_ir::FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
            &mut out_plain,
        )
        .unwrap();
    let wire_plain = String::from_utf8(out_plain.to_vec()).unwrap();
    assert!(!wire_plain.contains("safeguard_results"));

    let collected = gateway_ir::CollectedFlatResponse {
        stop_reason: gateway_ir::FlatStopReason::ToolUse,
        safeguard_results: Some(json!([
            { "tool_use_ids": ["toolu_CLI2"], "verdict": "approved" }
        ])),
        ..Default::default()
    };
    let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
    let body: serde_json::Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(
        body["safeguard_results"][0]["tool_use_ids"][0],
        "toolu_CLI2"
    );
}
