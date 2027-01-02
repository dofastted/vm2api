use super::*;

#[test]
fn same_index_kind_change_closes_thinking_before_text() {
    let mut encoder = AnthropicStreamEncoder::new();
    let mut out = BytesMut::new();
    for event in [
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "plan".into(),
        },
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "done".into(),
            phase: None,
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ] {
        encoder.encode(event, &mut out).unwrap();
    }
    let frames = parse_sse_frames(&out);
    let order: Vec<_> = frames
        .iter()
        .filter(|(ty, _)| matches!(ty.as_str(), "content_block_start" | "content_block_stop"))
        .map(|(ty, v)| (ty.as_str(), v["index"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        order,
        [
            ("content_block_start", 0),
            ("content_block_stop", 0),
            ("content_block_start", 1),
            ("content_block_stop", 1)
        ]
    );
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
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: None,
        },
        FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::ResponsesEncryptedContent {
                item_id: Some("rs_1".to_owned()),
                encrypted_content: "foreign".to_owned(),
                summary: vec![],
            },
        },
        FlatStreamEvent::TextDelta {
            index: 5,
            text: "Checking file.".to_owned(),
            phase: None,
        },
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

    let collected = collector.finish().unwrap();
    let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
    let json_body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(json_body["stop_reason"], "tool_use");
    assert_eq!(json_body["content"].as_array().unwrap().len(), 2);
    assert_eq!(json_body["content"][1]["input"], json!({"path": "a.rs"}));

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
fn stop_safeguard_results_render_in_message_delta_and_nonstream_body() {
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
