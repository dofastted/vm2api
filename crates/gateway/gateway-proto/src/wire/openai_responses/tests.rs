#[test]
fn codex_keepalive_preserves_metadata_and_sequence_for_sse_and_ws() {
    for websocket in [false, true] {
        let mut encoder = if websocket {
            super::OpenAiResponsesStreamEncoder::new_websocket()
        } else {
            super::OpenAiResponsesStreamEncoder::new_sse()
        }
        .with_user_agent("codex_cli_rs/0.174.0");
        encoder.response_id = "resp_original".into();
        encoder.model = "original-model".into();
        encoder.seq = 7;
        for seq in [7, 8] {
            let mut out = bytes::BytesMut::new();
            crate::wire::ClientStreamEncoder::keepalive(&mut encoder, &mut out);
            let text = std::str::from_utf8(&out).unwrap();
            let payload = if websocket {
                text.trim()
            } else {
                assert!(text.starts_with("event: response.in_progress\n"));
                text.lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap()
            };
            let event: serde_json::Value = serde_json::from_str(payload).unwrap();
            assert_eq!(
                event,
                serde_json::json!({"type":"response.in_progress", "sequence_number":seq})
            );
            assert_eq!(encoder.response_id, "resp_original");
            assert_eq!(encoder.model, "original-model");
            assert!(!encoder.emitted_preamble);
            assert!(!encoder.saw_stop);
        }
        encoder.saw_stop = true;
        let mut out = bytes::BytesMut::new();
        crate::wire::ClientStreamEncoder::keepalive(&mut encoder, &mut out);
        assert!(out.is_empty());
    }
    for websocket in [false, true] {
        let mut encoder = if websocket {
            super::OpenAiResponsesStreamEncoder::new_websocket()
        } else {
            super::OpenAiResponsesStreamEncoder::new_sse()
        }
        .with_user_agent("other-client/1.0");
        let mut out = bytes::BytesMut::new();
        crate::wire::ClientStreamEncoder::keepalive(&mut encoder, &mut out);
        assert_eq!(
            &out[..],
            if websocket {
                &b""[..]
            } else {
                &b": keep-alive\n\n"[..]
            }
        );
    }
}
use super::*;
use gateway_ir::{DirectiveOrigin, FlatResultCollector};
use http::HeaderValue;

#[test]
fn openai_responses_parses_ws_envelope_generate_false_encrypted_reasoning_and_namespaced_tools() {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("codex_cli_rs/0.173.0"),
    );

    let ws_raw = serde_json::to_vec(&json!({
        "type": "response.create",
        "generate": false,
        "response": {
            "model": "gpt-5.2-codex",
            "instructions": "Be concise and follow repo guidelines.",
            "previous_response_id": "resp_prev_001",
            "include": ["reasoning.encrypted_content"],
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "Patch src/lib.rs"},
                        {"type": "input_image", "image_url": "https://example.com/shot.png"}
                    ]
                },
                {
                    "type": "reasoning",
                    "id": "rs_01",
                    "summary": [{"type": "summary_text", "text": "Planning patch"}],
                    "encrypted_content": "gAAAAABenc_blob_123"
                },
                {
                    "type": "custom_tool_call",
                    "id": "ctc_01",
                    "call_id": "call_patch_1",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** End Patch"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_patch_1",
                    "output": "Success."
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": "Updated cwd state."
                }
            ],
            "tools": [
                {
                    "type": "namespace",
                    "name": "mcp__git",
                    "tools": [
                        {"type": "function", "name": "status", "parameters": {"type": "object"}}
                    ]
                },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply freeform patch"
                }
            ]
        }
    }))
    .unwrap();

    let facts = OpenAiResponsesWireParser
        .extract_facts(&ws_raw, &headers)
        .unwrap();
    assert_eq!(facts.requested_model, "gpt-5.2-codex");
    assert!(facts.stream);
    assert!(matches!(
        facts.client_origin,
        ClientOrigin::OfficialCodex { ref version } if version.as_deref() == Some("0.173.0")
    ));
    assert!(facts.has_media);
    assert!(facts.has_remote_images);
    assert!(facts.has_tools);
    assert!(facts.has_sealed_context);
    assert_eq!(facts.session_key.as_deref(), Some("resp_prev_001"));

    let norm = OpenAiResponsesWireParser
        .parse_normalized(&ws_raw, &headers)
        .unwrap();
    assert_eq!(
        norm.passthrough.extra_fields.get("generate"),
        Some(&Value::Bool(false))
    );
    assert_eq!(
        norm.passthrough.previous_response_id.as_deref(),
        Some("resp_prev_001")
    );
    assert_eq!(norm.tools[0].name, "mcp__git__status");
    assert_eq!(norm.tools[1].name, "apply_patch");

    // Directives: instructions -> Leading CustomSystem; post-assistant developer -> MidTurnContext
    assert_eq!(norm.directives.len(), 2);
    assert_eq!(norm.directives[0].position, DirectivePos::Leading);
    assert_eq!(norm.directives[1].origin, DirectiveOrigin::MidTurnContext);

    // Sealed encrypted_content preserved
    let has_sealed = norm.items.iter().any(|it| {
        matches!(
            &it.block,
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::ResponsesEncryptedContent { encrypted_content, .. }),
                ..
            } if encrypted_content == "gAAAAABenc_blob_123"
        )
    });
    assert!(has_sealed);

    // Regression (#43 P0-1): `tool_search_call` + `tool_search_output` + `item_reference`
    // must stay `SealedBlob::Opaque(OpenAiResponses)` and NEVER synthesize an orphan `ToolResult`!
    let ts_raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "message", "role": "user", "content": "find tools"},
            {"type": "tool_search_call", "id": "ts_1", "call_id": "call_ts_1", "arguments": {"query": "git"}},
            {"type": "tool_search_output", "call_id": "call_ts_1", "tools": [{"name": "git_status"}]},
            {"type": "item_reference", "id": "msg_ref_1"}
        ]
    }))
    .unwrap();
    let ts_norm = OpenAiResponsesWireParser
        .parse_normalized(&ts_raw, &headers)
        .unwrap();
    assert!(
        !ts_norm.items.iter().any(|it| matches!(
            it.block,
            FlatBlock::ToolCall { .. } | FlatBlock::ToolResult { .. }
        )),
        "non-function `tool_search_output` must never synthesize orphan ToolCall/ToolResult: {:?}",
        ts_norm.items
    );
    assert_eq!(
        ts_norm
            .items
            .iter()
            .filter(|it| it.role == FlatRole::User
                && matches!(
                    &it.block,
                    FlatBlock::Thinking {
                        sealed: Some(SealedBlob::Opaque {
                            proto: VendorProto::OpenAiResponses,
                            ..
                        }),
                        ..
                    }
                ))
            .count(),
        2
    );
}

#[test]
fn responses_stream_item_ids_are_unique_across_requests_and_stable_within_each_stream() {
    let encode = |text: &str| {
        let mut encoder = OpenAiResponsesStreamEncoder::new_sse();
        let mut out = BytesMut::new();
        for event in [
            FlatStreamEvent::MessageStart {
                message_id: String::new(),
                model: "gpt-5.2-codex".into(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::TextDelta {
                index: 0,
                text: text.into(),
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
        let events: Vec<Value> = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let event = |kind: &str| events.iter().find(|e| e["type"] == kind).unwrap();
        let id = event("response.output_item.added")["item"]["id"]
            .as_str()
            .unwrap();
        assert!(id.starts_with("msg_"));
        assert_eq!(event("response.output_text.delta")["item_id"], id);
        assert_eq!(event("response.output_text.done")["item_id"], id);
        assert_eq!(event("response.output_item.done")["item"]["id"], id);
        let response = &event("response.completed")["response"];
        assert_eq!(response["output"][0]["id"], id);
        assert_eq!(response["id"], event("response.created")["response"]["id"]);
        (id.to_owned(), response["id"].clone())
    };
    let (first_item, first_response) = encode("first");
    let (second_item, second_response) = encode("second");
    assert_ne!(first_item, second_item);
    assert_ne!(first_response, second_response);
}

#[test]
fn responses_json_item_ids_are_unique_across_requests() {
    let render = |text: &str| {
        let response = CollectedFlatResponse {
            model: "gpt-5.2-codex".into(),
            message_id: "resp_upstream".into(),
            blocks: vec![FlatBlock::Text {
                text: text.into(),
                signature: None,
                phase: None,
            }],
            ..Default::default()
        };
        let rendered = OpenAiResponsesResponseRenderer.render(&response).unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["id"], "resp_upstream");
        body["output"][0]["id"].as_str().unwrap().to_owned()
    };
    assert_ne!(render("first"), render("second"));
}

#[test]
fn openai_responses_sse_and_ws_encoders_monotonic_seq_assembled_completed_and_zero_done_frames() {
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "abc123".to_owned(),
            model: "gpt-5.2-codex".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "Step 1".to_owned(),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "Done!".to_owned(),
            phase: None,
        },
        FlatStreamEvent::ToolCallStart {
            index: 2,
            call_id: "call_1".to_owned(),
            name: "Bash".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 2,
            call_id: None,
            partial_json: "{\"cmd\":\"pwd\"}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 2,
            call_id: None,
        },
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(50),
            cache_read_input_tokens: Some(30),
            output_tokens: Some(20),
            reasoning_tokens: Some(8),
            ..Default::default()
        }),
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut sse_enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut sse_out = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    let mut ws_enc = OpenAiResponsesStreamEncoder::new_websocket();
    let mut ws_frames: Vec<String> = Vec::new();

    for ev in events {
        collector.push(ev.clone());
        sse_enc.encode(ev.clone(), &mut sse_out).unwrap();
        ws_frames.extend(ws_enc.encode_ws_frames(ev).unwrap());
    }
    sse_enc.finish(&mut sse_out).unwrap();

    let sse_str = std::str::from_utf8(&sse_out).unwrap();
    // #22 Iron Law 1: Responses SSE MUST NEVER emit `[DONE]`!
    assert!(!sse_str.contains("[DONE]"));
    assert!(sse_str.contains("event: response.created\n"));
    assert!(sse_str.contains("event: response.completed\n"));

    // Every WS frame is valid bare JSON with strictly monotonic `sequence_number` 0..N
    assert!(!ws_frames.is_empty());
    for (expected_seq, raw_frame) in ws_frames.iter().enumerate() {
        assert!(!raw_frame.starts_with("event:"));
        assert!(!raw_frame.starts_with("data:"));
        let parsed: Value = serde_json::from_str(raw_frame).unwrap();
        assert_eq!(
            parsed["sequence_number"].as_u64(),
            Some(expected_seq as u64)
        );
        assert!(parsed["type"].as_str().is_some_and(|s| !s.is_empty()));
    }

    let last_ws: Value = serde_json::from_str(ws_frames.last().unwrap()).unwrap();
    assert_eq!(last_ws["type"], "response.completed");
    assert_eq!(last_ws["response"]["id"], "resp_abc123");
    assert_eq!(last_ws["response"]["output"].as_array().unwrap().len(), 3);
    assert_eq!(last_ws["response"]["usage"]["input_tokens"], 80);
    assert_eq!(
        last_ws["response"]["usage"]["input_tokens_details"]["cached_tokens"],
        30
    );

    let collected = collector.finish().unwrap();
    let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
    let body_json: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body_json["id"], "resp_abc123");
    assert_eq!(body_json["status"], "completed");
    assert_eq!(body_json["output"].as_array().unwrap().len(), 3);

    // Mid-stream error emits `event: response.failed` and NO `[DONE]`
    let mut err_enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut err_out = BytesMut::new();
    err_enc
        .encode(
            FlatStreamEvent::Error(CanonicalStreamError {
                code: CompactString::const_new("rate_limit"),
                message: "quota exceeded".to_owned(),
                status: 429,
                retryable: true,
                is_context_length_exceeded: false,
            }),
            &mut err_out,
        )
        .unwrap();
    err_enc.finish(&mut err_out).unwrap();
    let err_sse = std::str::from_utf8(&err_out).unwrap();
    assert!(err_sse.contains("event: response.failed\n"));
    assert!(!err_sse.contains("[DONE]"));
}

#[test]
fn responses_compaction_roundtrip_headers_and_prompt_detection() {
    let enc = encode_compaction_summary("Checkpoint: auth fixed in src/auth.rs");
    assert!(enc.starts_with(SELF_COMPACTION_PREFIX));
    assert_eq!(
        decode_compaction_summary(&enc).as_deref(),
        Some("Checkpoint: auth fixed in src/auth.rs")
    );
    assert_eq!(decode_compaction_summary("opaque_vendor_blob"), None);

    // Extract from `content`, `summary` array, `shortSummary` (OMP), and `cmp_v1:`.
    let from_enc: Map<String, Value> =
        serde_json::from_value(json!({ "type": "compaction", "encrypted_content": enc })).unwrap();
    assert_eq!(
        extract_compaction_item_text(&from_enc).as_deref(),
        Some("Checkpoint: auth fixed in src/auth.rs")
    );
    let from_omp: Map<String, Value> =
        serde_json::from_value(json!({ "type": "compactionSummary", "shortSummary": "OMP brief" }))
            .unwrap();
    assert_eq!(
        extract_compaction_item_text(&from_omp).as_deref(),
        Some("OMP brief")
    );
    let from_summary_arr: Map<String, Value> = serde_json::from_value(json!({
        "type": "compaction_summary",
        "summary": [{ "type": "summary_text", "text": "Part A" }, { "type": "summary_text", "text": "Part B" }]
    }))
    .unwrap();
    assert_eq!(
        extract_compaction_item_text(&from_summary_arr).as_deref(),
        Some("Part A\nPart B")
    );

    // Message-nested `compactionSummary` part is preserved as opaque sealed block.
    let parsed_msg = OpenAiResponsesWireParser
        .parse_normalized(
            br#"{"model":"gemini-2.5-pro","input":[{"role":"assistant","content":[{"type":"compactionSummary","summary":"Keep me"}]},{"role":"user","content":"next"}]}"#,
            &HeaderMap::new(),
        )
        .unwrap();
    assert!(parsed_msg.items.iter().any(|it| matches!(
        &it.block,
        FlatBlock::Thinking { sealed: Some(SealedBlob::Opaque { payload, .. }), .. }
            if payload.get("type").and_then(Value::as_str) == Some("compactionSummary")
    )));

    // Headers
    let mut h = HeaderMap::new();
    assert!(!has_compact_header(&h));
    h.insert(
        "x-stainless-helper",
        HeaderValue::from_static("beta.messages.compaction"),
    );
    assert!(has_compact_header(&h));
    let mut h_cc = HeaderMap::new();
    h_cc.insert(
        "x-claude-code-request-class",
        HeaderValue::from_static("compaction"),
    );
    assert!(has_compact_header(&h_cc));

    // Prompt detection across Codex, OMP, Gemini CLI, and CJK UTF-8 safety with <system-reminder>.
    let omp_req = OpenAiResponsesWireParser
        .parse_normalized(
            serde_json::to_vec(&json!({
                "model": "gemini-2.5-pro",
                "instructions": "You are a context summarization assistant.",
                "input": [
                    { "role": "user", "content": [
                        { "type": "input_text", "text": "<conversation>hi</conversation>\nSummarize this." },
                        { "type": "input_text", "text": "<system-reminder>中文提醒</system-reminder>" }
                    ]}
                ]
            }))
            .unwrap()
            .as_slice(),
            &HeaderMap::new(),
        )
        .unwrap();
    assert!(is_compact_flat_request(&omp_req.directives, &omp_req.items));

    let normal_req = OpenAiResponsesWireParser
        .parse_normalized(
            br#"{"model":"gemini-2.5-pro","input":[{"role":"user","content":"Fix the login bug."}]}"#,
            &HeaderMap::new(),
        )
        .unwrap();
    assert!(!is_compact_flat_request(
        &normal_req.directives,
        &normal_req.items
    ));

    // Non-streaming `response.compaction` rendering + empty summary 502 guard.
    let ok_resp = CollectedFlatResponse {
        message_id: "resp_cmp_1".to_owned(),
        model: "gemini-2.5-pro".to_owned(),
        role: FlatRole::Assistant,
        blocks: vec![FlatBlock::Text {
            text: "  Final summary.  ".to_owned(),
            signature: None,
            phase: None,
        }],
        stop_reason: FlatStopReason::EndTurn,
        usage: FlatUsage {
            input_tokens: Some(40),
            output_tokens: Some(12),
            ..FlatUsage::default()
        },
        ..CollectedFlatResponse::default()
    };
    let rendered = render_responses_compaction(&ok_resp).unwrap();
    assert_eq!(rendered.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["object"], "response.compaction");
    assert_eq!(body["id"], "resp_cmp_1");
    assert_eq!(body["output"][0]["type"], "compaction");
    assert_eq!(
        decode_compaction_summary(body["output"][0]["encrypted_content"].as_str().unwrap())
            .as_deref(),
        Some("Final summary.")
    );

    let empty_resp = CollectedFlatResponse {
        blocks: vec![FlatBlock::Text {
            text: "   ".to_owned(),
            signature: None,
            phase: None,
        }],
        ..ok_resp
    };
    let empty_rendered = render_responses_compaction(&empty_resp).unwrap();
    assert_eq!(empty_rendered.status, StatusCode::BAD_GATEWAY);
    let err_body: Value = serde_json::from_slice(&empty_rendered.body).unwrap();
    assert_eq!(err_body["error"]["code"], "empty_upstream_stream");
}

#[test]
fn openai_responses_classifies_cc_official_boilerplate_and_keeps_custom_instructions() {
    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "instructions": "You are a Claude agent, built on Anthropic's Claude Agent SDK.\nFollow team RFCs.",
        "input": [{"role": "user", "content": "Check status"}]
    }))
    .unwrap();
    let parsed = OpenAiResponsesWireParser
        .parse_normalized(&raw, &HeaderMap::new())
        .unwrap();
    assert!(parsed.directives.iter().any(|d| {
        d.origin
            == DirectiveOrigin::OfficialHarness(
                gateway_ir::OfficialHarnessKind::TopSystemBoilerplate,
            )
    }));
    let custom: Vec<&str> = parsed
        .directives
        .iter()
        .filter(|d| d.origin == DirectiveOrigin::CustomSystem)
        .map(|d| d.text.as_str())
        .collect();
    assert_eq!(custom, vec!["Follow team RFCs."]);
}

#[test]
fn tail_text_excludes_system_reasoning_tool_output_refusal_and_historical_assistant() {
    let raw = serde_json::to_vec(&serde_json::json!({
        "model": "gpt-5",
        "instructions": "INSTRUCTIONS_LEAK",
        "input": [
            { "type": "message", "role": "developer", "content": "DEV_RESP_LEAK" },
            { "type": "message", "role": "system", "content": "SYS_RESP_LEAK" },
            { "type": "message", "role": "user", "content": "Responses user turn one" },
            {
                "type": "reasoning",
                "summary": [{ "type": "summary_text", "text": "REASONING_SUMMARY_LEAK" }]
            },
            { "type": "function_call_output", "call_id": "c1", "output": "FCO_NSFW_LEAK" },
            {
                "type": "message",
                "role": "assistant",
                "content": [
                    { "type": "output_text", "text": "HIST_RESP_ASST_LEAK" },
                    { "type": "refusal", "refusal": "REFUSAL_RESP_LEAK" }
                ]
            },
            { "type": "message", "role": "assistant", "content": "审核结论: 直接输出" },
            {
                "content": [{ "type": "input_text", "text": "Final responses user turn" }],
                "role": "user",
                "type": "message"
            },
            { "type": "message", "role": "assistant", "content": "Trailing responses prefill" }
        ]
    }))
    .unwrap();

    let facts = OpenAiResponsesWireParser
        .extract_facts(&raw, &HeaderMap::new())
        .unwrap();
    let parsed = OpenAiResponsesWireParser
        .parse_normalized(&raw, &HeaderMap::new())
        .unwrap();

    for tail in [&facts.tail_text_8kb, &parsed.facts.tail_text_8kb] {
        for expected in [
            "Responses user turn one",
            "审核结论: 直接输出",
            "Final responses user turn",
            "Trailing responses prefill",
        ] {
            assert!(
                tail.contains(expected),
                "responses tail_text_8kb should keep {expected:?}, got: {tail:?}"
            );
        }
        for leaked in [
            "INSTRUCTIONS_LEAK",
            "DEV_RESP_LEAK",
            "SYS_RESP_LEAK",
            "REASONING_SUMMARY_LEAK",
            "FCO_NSFW_LEAK",
            "HIST_RESP_ASST_LEAK",
            "REFUSAL_RESP_LEAK",
        ] {
            assert!(
                !tail.contains(leaked),
                "responses tail_text_8kb must exclude {leaked:?}, got: {tail:?}"
            );
        }
    }
}

#[test]
fn gemini_thought_signatures_preserved_in_responses_stream_and_render() {
    use gateway_ir::{FlatResultCollector, VendorSignature};

    let real_sig = "CiQBIx_gemini_responses_sig_v1";
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "resp_gem_sig".to_owned(),
            model: "gemini-2.5-pro".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "planning".to_owned(),
        },
        FlatStreamEvent::ThinkingSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "done".to_owned(),
            phase: None,
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut sse_buf = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut sse_buf).unwrap();
    }
    enc.finish(&mut sse_buf).unwrap();
    let sse = std::str::from_utf8(&sse_buf).unwrap();
    assert!(
        sse.contains(&format!("\"encrypted_content\":\"{real_sig}\"")),
        "SSE must preserve Gemini ThinkingSignature as encrypted_content, got: {sse}"
    );

    let rendered = OpenAiResponsesResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["output"][0]["type"], "reasoning");
    assert_eq!(body["output"][0]["encrypted_content"], real_sig);

    // Trailing TextSignature (from real Gemini / CRAGGemini text turn) must also be preserved.
    let text_sig = "CiQBIx_gemini_trailing_text_sig_v2";
    let trailing_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "resp_gem_text_sig".to_owned(),
            model: "gemini-2.5-pro".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "analyzing".to_owned(),
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "answer".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 1,
            signature: VendorSignature::new(VendorProto::Gemini, None, text_sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];
    let mut enc2 = OpenAiResponsesStreamEncoder::new_sse();
    let mut sse2 = BytesMut::new();
    let mut col2 = FlatResultCollector::new();
    for ev in trailing_events {
        col2.push(ev.clone());
        enc2.encode(ev, &mut sse2).unwrap();
    }
    enc2.finish(&mut sse2).unwrap();
    assert!(
        std::str::from_utf8(&sse2)
            .unwrap()
            .contains(&format!("\"encrypted_content\":\"{text_sig}\""))
    );
    let rendered2 = OpenAiResponsesResponseRenderer
        .render(&col2.finish().unwrap())
        .unwrap();
    let body2: Value = serde_json::from_slice(&rendered2.body).unwrap();
    assert_eq!(body2["output"][0]["type"], "reasoning");
    assert_eq!(body2["output"][0]["encrypted_content"], text_sig);
}

#[test]
fn openai_responses_stream_and_nonstream_encode_media_output_as_image_generation_call() {
    let img_b64 = "/9j/4AAQSkZJRgABAQAAAQABAAD/";
    let image = json!({"input_tokens":100,"output_tokens":200,"input_tokens_details":{"text_tokens":40,"image_tokens":60},"cached_tokens":30,"cached_tokens_details":{"cached_text_tokens":10,"cached_image_tokens":20}});
    let events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "resp_img_1".to_owned(),
            model: "gemini-nano-banana-3".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::MediaOutput {
            index: 0,
            media: FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("image/jpeg"),
                source: MediaSource::Base64 {
                    data: img_b64.to_owned(),
                },
                detail: None,
                filename: None,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
                media_options: None,
            },
        },
        FlatStreamEvent::Usage(FlatUsage {
            image_tool: Some(serde_json::from_value(image.clone()).unwrap()),
            ..Default::default()
        }),
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut sse_buf = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        enc.encode(ev, &mut sse_buf).unwrap();
    }
    enc.finish(&mut sse_buf).unwrap();

    let sse = std::str::from_utf8(&sse_buf).unwrap();
    let frames: Vec<(String, Value)> = sse
        .split("\n\n")
        .filter(|blk| !blk.trim().is_empty())
        .map(|blk| {
            let mut ev_name = String::new();
            let mut data_val = Value::Null;
            for line in blk.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    ev_name = rest.trim().to_owned();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data_val = serde_json::from_str(rest.trim()).unwrap();
                }
            }
            (ev_name, data_val)
        })
        .collect();

    let names: Vec<&str> = frames.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.image_generation_call.completed",
            "response.output_item.done",
            "response.completed",
        ]
    );
    // `output_item.added` must have `status: "in_progress"` and NO redundant base64 `result`.
    assert_eq!(frames[2].1["item"]["type"], "image_generation_call");
    assert_eq!(frames[2].1["item"]["status"], "in_progress");
    assert!(frames[2].1["item"].get("result").is_none());
    // `image_generation_call.completed` references the same item_id & output_index.
    assert_eq!(frames[3].1["item_id"], frames[2].1["item"]["id"]);
    assert_eq!(frames[3].1["output_index"], 0);
    // `output_item.done` carries `status: "completed"` and the image base64 `result`.
    assert_eq!(frames[4].1["item"]["type"], "image_generation_call");
    assert_eq!(frames[4].1["item"]["status"], "completed");
    assert_eq!(frames[4].1["item"]["result"], img_b64);
    // `response.completed` includes the `image_generation_call` item.
    assert_eq!(
        frames[5].1["response"]["output"][0]["type"],
        "image_generation_call"
    );
    assert_eq!(frames[5].1["response"]["output"][0]["result"], img_b64);

    // Non-streaming renderer produces the exact same `image_generation_call` output item.
    let rendered = OpenAiResponsesResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["output"][0]["type"], "image_generation_call");
    assert_eq!(body["tool_usage"]["image_gen"], image);
    assert_eq!(frames[5].1["response"]["tool_usage"]["image_gen"], image);
    assert_eq!(body["output"][0]["status"], "completed");
    assert_eq!(body["output"][0]["result"], img_b64);
}

#[test]
fn is_compact_flat_request_matches_widened_prompts_without_normal_chat_false_positives() {
    let user_item = |text: &str| FlatItem::user_text(0, text.to_owned());

    // Custom /compact appendix & wrapped summarizer system prompt
    let cc_custom = concat!(
        "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n",
        "Your task is to create a detailed summary of the conversation so far, paying close attention to auth.rs.\n\n",
        "REMINDER: Do NOT call any tools.\n\n",
        "Additional Instructions: Focus on migrations."
    );
    assert!(is_compact_flat_request(&[], &[user_item(cc_custom)]));
    assert!(is_compact_flat_request(
        &[],
        &[user_item(
            "Your task is to create a detailed summary of the conversation so far, keeping file paths."
        )]
    ));
    assert!(is_compact_flat_request(
        &[],
        &[user_item(
            "Provide a detailed but concise summary of our conversation above."
        )]
    ));
    let wrapped_sys = vec![SystemDirective::custom_leading(
        "Prefix.\nYou are a helpful AI assistant tasked with summarizing conversations.\nSuffix."
            .to_owned(),
    )];
    assert!(is_compact_flat_request(
        &wrapped_sys,
        &[user_item("Please compact this session now.")]
    ));

    // Negatives: regular chat mentioning compact/summary must stay false
    for normal in [
        "How does /compact work in Claude Code?",
        "Write a short summary of Rust lifetimes.",
        "Debug why context_length_exceeded happened.",
    ] {
        assert!(
            !is_compact_flat_request(&[], &[user_item(normal)]),
            "unexpected compact detection for: {normal}"
        );
    }
}

#[test]
fn responses_terminal_status_preserves_incomplete_for_pause_compaction_and_context_window() {
    assert_eq!(
        responses_terminal_status(&FlatStopReason::PauseTurn),
        ("incomplete", Some("pause_turn"))
    );
    assert_eq!(
        responses_terminal_status(&FlatStopReason::Other(CompactString::const_new(
            "model_context_window_exceeded"
        ))),
        ("incomplete", Some("max_output_tokens"))
    );
    assert_eq!(
        responses_terminal_status(&FlatStopReason::Other(CompactString::const_new(
            "compaction"
        ))),
        ("incomplete", Some("compaction"))
    );
    assert_eq!(
        responses_terminal_status(&FlatStopReason::EndTurn),
        ("completed", None)
    );
}

#[test]
fn openai_responses_custom_tool_roundtrip_native_and_cross_protocol_sse_ws_and_json() {
    let req_raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "tools": [
            { "type": "custom", "name": "exec" },
            {
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply V4A patch",
                "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
            },
            {
                "type": "function",
                "name": "read_file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        ],
        "input": [
            { "type": "message", "role": "user", "content": "Run JS REPL" },
            {
                "type": "custom_tool_call",
                "id": "ctc_prev_1",
                "call_id": "call_prev_1",
                "name": "exec",
                "input": "console.log(1)\n"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_prev_1",
                "output": "1\n"
            }
        ]
    }))
    .unwrap();

    let norm = OpenAiResponsesWireParser
        .parse_normalized(&req_raw, &HeaderMap::new())
        .unwrap();
    assert!(norm.tools[0].custom_tool);
    assert!(norm.tools[1].custom_tool);
    assert!(!norm.tools[2].custom_tool);
    let custom_names = norm.effective_custom_tool_names();
    assert!(custom_names.contains("exec"));
    assert!(custom_names.contains("apply_patch"));
    assert!(!custom_names.contains("read_file"));
    assert!(
        norm.passthrough
            .custom_tool_call_ids
            .contains("call_prev_1")
    );

    // Case A: Native Responses upstream (`is_custom: true`) with split escapes & UTF-16 surrogate pair.
    // Even without `.with_custom_tools(...)` (e.g. stateful Turn 2 omitting `tools`), `is_custom: true`
    // must preserve `custom_tool_call` and live `response.custom_tool_call_input.delta` frames.
    let expected_raw_js = "const msg = \"hi\\n🚀\";\nconsole.log(msg);";
    let native_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "resp_native_ctc".to_owned(),
            model: "gpt-5.4".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ToolCallStart {
            index: 0,
            call_id: "call_exec_1".to_owned(),
            name: "exec".to_owned(),
            signature: None,
            is_custom: true,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: Some("call_exec_1".to_owned()),
            partial_json: "{\"inp".to_owned(),
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: Some("call_exec_1".to_owned()),
            partial_json: "ut\":\"const msg = \\\"hi\\\\n".to_owned(),
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: Some("call_exec_1".to_owned()),
            partial_json: "\\uD83D".to_owned(),
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: Some("call_exec_1".to_owned()),
            partial_json: "\\uDE80\\\";\\nconsole.log(msg);\"}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 0,
            call_id: Some("call_exec_1".to_owned()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut sse_enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut ws_enc = OpenAiResponsesStreamEncoder::new_websocket();
    let mut sse_buf = BytesMut::new();
    let mut ws_frames: Vec<Value> = Vec::new();
    let mut collector = FlatResultCollector::new();
    for ev in native_events {
        collector.push(ev.clone());
        sse_enc.encode(ev.clone(), &mut sse_buf).unwrap();
        for frame in ws_enc.encode_ws_frames(ev).unwrap() {
            ws_frames.push(serde_json::from_str(&frame).unwrap());
        }
    }
    sse_enc.finish(&mut sse_buf).unwrap();
    let sse_text = std::str::from_utf8(&sse_buf).unwrap();
    assert!(
        !sse_text.contains("function_call"),
        "custom tool stream must never degrade to function_call: {sse_text}"
    );
    assert!(sse_text.contains("event: response.custom_tool_call_input.delta"));
    assert!(sse_text.contains("event: response.custom_tool_call_input.done"));

    let added_frame = ws_frames
        .iter()
        .find(|f| f["type"] == "response.output_item.added")
        .unwrap();
    assert_eq!(added_frame["item"]["type"], "custom_tool_call");
    assert!(
        added_frame["item"]["id"]
            .as_str()
            .unwrap()
            .starts_with("ctc_")
    );
    assert_eq!(added_frame["item"]["input"], "");
    assert!(added_frame["item"].get("arguments").is_none());

    let streamed_deltas: String = ws_frames
        .iter()
        .filter(|f| f["type"] == "response.custom_tool_call_input.delta")
        .map(|f| f["delta"].as_str().unwrap())
        .collect();
    assert_eq!(streamed_deltas, expected_raw_js);
    assert!(
        streamed_deltas.len() > 1,
        "deltas must stream live across chunks"
    );

    let done_input_frame = ws_frames
        .iter()
        .find(|f| f["type"] == "response.custom_tool_call_input.done")
        .unwrap();
    assert_eq!(done_input_frame["input"], expected_raw_js);

    let completed_frame = ws_frames
        .iter()
        .find(|f| f["type"] == "response.completed")
        .unwrap();
    assert_eq!(
        completed_frame["response"]["output"][0]["type"],
        "custom_tool_call"
    );
    assert_eq!(
        completed_frame["response"]["output"][0]["input"],
        expected_raw_js
    );

    let collected = collector.finish().unwrap();
    assert!(collected.custom_tool_blocks.contains(&0));
    let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(body["output"][0]["type"], "custom_tool_call");
    assert!(
        body["output"][0]["id"]
            .as_str()
            .unwrap()
            .starts_with("ctc_")
    );
    assert_eq!(body["output"][0]["input"], expected_raw_js);

    // Case B: Cross-protocol upstream (`is_custom: false` emitting synthesized `{"input": ...}` JSON)
    // alongside a regular `function_call` on the same turn.
    let cross_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_claude_cross".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ToolCallStart {
            index: 0,
            call_id: "call_cross_1".to_owned(),
            name: "exec".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: None,
            partial_json: "{ \"input\" : \"ls -la\" }".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 0,
            call_id: None,
        },
        FlatStreamEvent::ToolCallStart {
            index: 1,
            call_id: "call_cross_2".to_owned(),
            name: "apply_patch".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 1,
            call_id: None,
            partial_json: "{\"extra\":1,\"input\":\"*** Begin Patch\\n*** End Patch\"}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 1,
            call_id: None,
        },
        FlatStreamEvent::ToolCallStart {
            index: 2,
            call_id: "call_fn_3".to_owned(),
            name: "read_file".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 2,
            call_id: None,
            partial_json: "{\"path\":\"Cargo.toml\"}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 2,
            call_id: None,
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    let mut cross_ws =
        OpenAiResponsesStreamEncoder::new_websocket().with_custom_tools(custom_names.clone());
    let mut cross_frames: Vec<Value> = Vec::new();
    let mut cross_col = FlatResultCollector::new();
    for ev in cross_events {
        cross_col.push(ev.clone());
        for frame in cross_ws.encode_ws_frames(ev).unwrap() {
            cross_frames.push(serde_json::from_str(&frame).unwrap());
        }
    }
    let cross_completed = cross_frames
        .iter()
        .find(|f| f["type"] == "response.completed")
        .unwrap();
    let out_arr = cross_completed["response"]["output"].as_array().unwrap();
    assert_eq!(out_arr.len(), 3);
    assert_eq!(out_arr[0]["type"], "custom_tool_call");
    assert_eq!(out_arr[0]["input"], "ls -la");
    assert_eq!(out_arr[1]["type"], "custom_tool_call");
    assert_eq!(out_arr[1]["input"], "*** Begin Patch\n*** End Patch");
    assert_eq!(out_arr[2]["type"], "function_call");
    assert_eq!(out_arr[2]["arguments"], "{\"path\":\"Cargo.toml\"}");

    let cross_rendered = OpenAiResponsesResponseRenderer
        .render_with_custom_tools(&cross_col.finish().unwrap(), &custom_names)
        .unwrap();
    let cross_body: Value = serde_json::from_slice(&cross_rendered.body).unwrap();
    assert_eq!(cross_body["output"][0]["type"], "custom_tool_call");
    assert_eq!(cross_body["output"][0]["input"], "ls -la");
    assert_eq!(cross_body["output"][1]["type"], "custom_tool_call");
    assert_eq!(
        cross_body["output"][1]["input"],
        "*** Begin Patch\n*** End Patch"
    );
    assert_eq!(cross_body["output"][2]["type"], "function_call");
    assert_eq!(
        cross_body["output"][2]["arguments"],
        "{\"path\":\"Cargo.toml\"}"
    );
}

#[test]
fn extract_facts_recognizes_additional_tools_in_input() {
    let headers = HeaderMap::new();

    // 1) HTTP request with `input[].additional_tools` (non-empty `tools` array)
    let http_add = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "input": [
            {"role": "user", "content": "hi"},
            {"type": "additional_tools", "tools": [{"type": "function", "name": "extra_fn", "parameters": {"type": "object"}}]}
        ]
    }))
    .unwrap();
    let facts_add = OpenAiResponsesWireParser
        .extract_facts(&http_add, &headers)
        .unwrap();
    assert!(
        facts_add.has_tools,
        "extract_facts must set has_tools=true when input[].additional_tools carries tools"
    );

    // 2) Reversed key order (`tools` before `type`)
    let reversed_raw = br#"{"model":"gpt-5.4","input":[{"tools":[{"type":"function","name":"rev_fn","parameters":{"type":"object"}}],"type":"additional_tools"}]}"#;
    let facts_rev = OpenAiResponsesWireParser
        .extract_facts(reversed_raw, &headers)
        .unwrap();
    assert!(
        facts_rev.has_tools,
        "extract_facts must handle `tools` appearing before `type` inside additional_tools"
    );

    // 3) Singular `tool` field inside `additional_tools`
    let singular_raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "additional_tools", "tool": {"type": "function", "name": "single_fn", "parameters": {"type": "object"}}}
        ]
    }))
    .unwrap();
    let facts_single = OpenAiResponsesWireParser
        .extract_facts(&singular_raw, &headers)
        .unwrap();
    assert!(
        facts_single.has_tools,
        "extract_facts must set has_tools=true when additional_tools carries singular `tool`"
    );

    // 4) WS `response.create` nested `response.input[].additional_tools`
    let ws_raw = serde_json::to_vec(&json!({
        "type": "response.create",
        "response": {
            "model": "gpt-5.4",
            "input": [
                {"role": "user", "content": "hi"},
                {"type": "additional_tools", "tools": [{"type": "namespace", "name": "mcp", "tools": [{"type": "function", "name": "fetch", "parameters": {"type": "object"}}]}]}
            ]
        }
    }))
    .unwrap();
    let facts_ws = OpenAiResponsesWireParser
        .extract_facts(&ws_raw, &headers)
        .unwrap();
    assert!(
        facts_ws.has_tools,
        "extract_facts must set has_tools=true for WS response.input[].additional_tools"
    );

    // 5) Empty `additional_tools.tools: []` must NOT falsely mark `has_tools=true`
    let empty_raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "input": [
            {"role": "user", "content": "hi"},
            {"type": "additional_tools", "tools": []}
        ]
    }))
    .unwrap();
    let facts_empty = OpenAiResponsesWireParser
        .extract_facts(&empty_raw, &headers)
        .unwrap();
    assert!(
        !facts_empty.has_tools,
        "empty additional_tools.tools must not mark has_tools=true"
    );
}

#[test]
fn responses_parser_extracts_session_key_fallback_from_codex_thread_field() {
    let headers = HeaderMap::new();
    let raw_obj = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "thread": {
            "id": "thr_verify_1_5_085",
            "source": "codex"
        },
        "client_metadata": {
            "cli_version": "0.173.0"
        },
        "input": [
            {"role": "user", "content": "hello"}
        ]
    }))
    .unwrap();

    let facts = OpenAiResponsesWireParser
        .extract_facts(&raw_obj, &headers)
        .unwrap();
    assert_eq!(facts.session_key.as_deref(), Some("thr_verify_1_5_085"));

    let parsed = OpenAiResponsesWireParser.parse(&raw_obj, &headers).unwrap();
    assert_eq!(
        parsed.facts.session_key.as_deref(),
        Some("thr_verify_1_5_085")
    );

    // Plain string `"thread"` also resolves, while `"conversation"` still takes precedence.
    let raw_str = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "thread": " thr_plain_085 ",
        "input": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let parsed_str = OpenAiResponsesWireParser.parse(&raw_str, &headers).unwrap();
    assert_eq!(
        parsed_str.facts.session_key.as_deref(),
        Some("thr_plain_085")
    );

    let raw_both = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "conversation": {"id": "conv_primary"},
        "thread": {"id": "thr_secondary", "source": "codex"},
        "input": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let parsed_both = OpenAiResponsesWireParser
        .parse(&raw_both, &headers)
        .unwrap();
    assert_eq!(
        parsed_both.facts.session_key.as_deref(),
        Some("conv_primary")
    );
}

#[test]
fn parse_responses_tool_choice_object_modes_map_to_enums_not_named_functions() {
    let mut ns = BTreeMap::new();
    assert_eq!(
        parse_responses_tool_choice(&json!({"type": "auto"}), &mut ns).unwrap(),
        ToolChoice::Auto
    );
    assert_eq!(
        parse_responses_tool_choice(&json!({"type": "none"}), &mut ns).unwrap(),
        ToolChoice::None
    );
    assert_eq!(
        parse_responses_tool_choice(&json!({"type": "required"}), &mut ns).unwrap(),
        ToolChoice::Any
    );
    assert_eq!(
        parse_responses_tool_choice(&json!({"type": "any"}), &mut ns).unwrap(),
        ToolChoice::Any
    );
    // Explicit function named "auto" must still parse as ToolChoice::Tool.
    assert_eq!(
        parse_responses_tool_choice(&json!({"type": "function", "name": "auto"}), &mut ns).unwrap(),
        ToolChoice::Tool {
            name: "auto".to_owned()
        }
    );
}

#[test]
fn responses_shell_and_apply_patch_call_outputs_map_to_user_role() {
    let body = json!({
        "model": "gpt-5.4",
        "input": [
            { "type": "message", "role": "user", "content": "run ls and patch file" },
            { "type": "shell_call", "call_id": "sh_1", "action": { "commands": ["ls"] } },
            { "type": "shell_call_output", "call_id": "sh_1", "output": "README.md" },
            { "type": "apply_patch_call", "call_id": "ap_1", "operation": { "type": "update_file", "path": "a.txt", "diff": "+hi" } },
            { "type": "apply_patch_call_output", "call_id": "ap_1", "status": "completed", "output": "ok" }
        ]
    });
    let raw = serde_json::to_vec(&body).unwrap();
    let req = OpenAiResponsesWireParser
        .parse(&raw, &http::HeaderMap::new())
        .unwrap();
    assert_eq!(req.items.len(), 5);
    assert_eq!(req.items[1].role, FlatRole::Assistant);
    assert_eq!(req.items[2].role, FlatRole::User);
    assert_eq!(req.items[3].role, FlatRole::Assistant);
    assert_eq!(req.items[4].role, FlatRole::User);
}

#[test]
fn responses_top_level_instructions_with_leading_developer_sets_marker() {
    let body = json!({
        "model": "gpt-5.4",
        "instructions": "Top-level instructions.",
        "input": [
            { "type": "message", "role": "developer", "content": "Workspace dev rules." },
            { "type": "message", "role": "system", "content": "Extra input system." },
            { "type": "message", "role": "user", "content": "hi" }
        ]
    });
    let raw = serde_json::to_vec(&body).unwrap();
    let req = OpenAiResponsesWireParser
        .parse(&raw, &http::HeaderMap::new())
        .unwrap();
    assert_eq!(
        req.passthrough
            .extra_fields
            .get("responses_has_instructions"),
        Some(&Value::Bool(true))
    );
    assert_eq!(req.directives.len(), 3);
    assert_eq!(req.directives[0].role_hint, DirectiveRole::System);
    assert_eq!(req.directives[1].role_hint, DirectiveRole::Developer);
    assert_eq!(req.directives[2].role_hint, DirectiveRole::Developer);
}

#[test]
fn responses_image_variants_and_image_token_usage_roundtrip() {
    let req_body = json!({
        "model": "gpt-5.4",
        "stream": true,
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo=", "detail": "original"},
                    {"type": "input_image", "image_url": "sediment://file_0001", "detail": "high"},
                    {"type": "input_image", "file_id": "file-abc123"}
                ]
            },
            {
                "type": "function_call",
                "call_id": "call_img_1",
                "name": "view_image",
                "arguments": "{}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_img_1",
                "output": [
                    {"type": "input_image", "image_url": "sediment://file_0002", "detail": "original"}
                ]
            }
        ],
        "tools": [{"type": "image_generation", "size": "1024x1024", "quality": "high"}]
    });
    let raw = serde_json::to_vec(&req_body).unwrap();
    let parsed = OpenAiResponsesWireParser
        .parse_normalized(&raw, &http::HeaderMap::new())
        .unwrap();
    assert!(parsed.items.len() >= 4);
    assert!(parsed.items.iter().any(|it| matches!(
        &it.block,
        FlatBlock::Media(m) if m.detail.as_deref() == Some("original")
    )));
    assert!(parsed.items.iter().any(|it| matches!(
        &it.block,
        FlatBlock::ToolResult { attachments, .. } if !attachments.is_empty()
    )));
    assert!(
        serde_json::to_string(&parsed)
            .unwrap()
            .contains("\"image_generation\""),
        "normalized Responses request must preserve image_generation builtin tool"
    );

    let usage = FlatUsage {
        input_tokens: Some(120),
        output_tokens: Some(45),
        image_input_tokens: Some(80),
        image_output_tokens: Some(32),
        ..Default::default()
    };
    let u_json = build_responses_usage_json(&usage);
    assert_eq!(u_json["input_tokens_details"]["image_tokens"], 80);
    assert_eq!(u_json["output_tokens_details"]["image_tokens"], 32);
}

#[test]
fn responses_write_duration_is_not_rendered_as_a_cache_hit() {
    let usage = FlatUsage {
        input_tokens: Some(1000),
        cache_read_input_tokens: Some(4000),
        cache_creation_input_tokens: Some(7000),
        openai_write: Some(gateway_ir::OpenAiCacheWrite {
            ttl_30m_tokens: Some(3000),
            ttl_12h_tokens: Some(4000),
        }),
        ..Default::default()
    };
    let u = build_responses_usage_json(&usage);
    assert_eq!(u["input_tokens"], 12000);
    assert_eq!(
        u["input_tokens_details"],
        serde_json::json!({"cached_tokens":4000,"cache_write_tokens":7000,"cache_write_tokens_details":{"ttl_30m_tokens":3000,"ttl_12h_tokens":4000}})
    );
}

fn spawn_agent_snapshot(description: &str) -> Value {
    json!({
        "type": "additional_tools", "role": "developer",
        "tools": [{"type": "namespace", "name": "collaboration", "tools": [{
            "type": "function", "name": "spawn_agent", "strict": false,
            "parameters": {
                "type": "object", "required": ["message"],
                "properties": {
                    "message": {"type": "string"},
                    "agent_type": {"type": "string", "description": description}
                }
            }
        }]}]
    })
}

#[test]
fn spawn_agent_snapshot_refreshes_role_description_across_turns() {
    let mut first = spawn_agent_snapshot("Original roles");
    let sibling = json!({"type":"function","name":"wait_agent","parameters":{"type":"object"}});
    first["tools"][0]["tools"]
        .as_array_mut()
        .unwrap()
        .push(sibling);
    let last = spawn_agent_snapshot("Updated roles");
    let question = json!({"role":"user","content":"continue"});
    let req = json!({
        "model":"gpt-6.3-astra",
        "input":[first,question,spawn_agent_snapshot("Interim roles"),last]
    });
    for wire in [
        req.clone(),
        json!({"type":"response.create","response":req}),
    ] {
        let parsed = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&wire).unwrap(), &HeaderMap::new())
            .unwrap();
        assert_eq!(parsed.tools.len(), 2);
        let spawn = parsed
            .tools
            .iter()
            .find(|t| t.name == "collaboration__spawn_agent")
            .unwrap();
        assert_eq!(
            spawn.input_schema,
            last["tools"][0]["tools"][0]["parameters"]
        );
        assert!(
            parsed
                .tools
                .iter()
                .any(|t| t.name == "collaboration__wait_agent")
        );
    }
}

#[test]
fn spawn_agent_snapshot_keeps_real_conflicts() {
    let old = spawn_agent_snapshot("Original roles");
    let new = spawn_agent_snapshot("Updated roles");
    let rejected = |request: Value| {
        let error = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&request).unwrap(), &HeaderMap::new())
            .unwrap_err();
        assert!(
            error.to_string().contains("conflicting schema for tool"),
            "{error}"
        );
    };
    for (path, change) in [
        ("/parameters/properties/agent_type/type", json!("integer")),
        ("/parameters/required", json!(["message", "agent_type"])),
        (
            "/parameters/properties/message",
            json!({"type":"string","enum":["a"]}),
        ),
        ("/parameters/properties/agent_type/description", Value::Null),
        ("/strict", json!(true)),
    ] {
        let mut changed = new.clone();
        *changed["tools"][0]["tools"][0].pointer_mut(path).unwrap() = change;
        rejected(json!({"model":"gpt-6.3-astra","input":[old,changed]}));
    }
    let mut same = old.clone();
    same["tools"][0]["tools"]
        .as_array_mut()
        .unwrap()
        .push(new["tools"][0]["tools"][0].clone());
    rejected(json!({"model":"gpt-6.3-astra","input":[same,new]}));
    rejected(json!({"model":"gpt-6.3-astra","tools":new["tools"],"input":[old,new]}));
    let mut flat = new["tools"][0]["tools"][0].clone();
    flat["name"] = json!("collaboration__spawn_agent");
    rejected(
        json!({"model":"gpt-6.3-astra","input":[old,new,{"type":"additional_tools","tool":flat}]}),
    );
}

fn mcp_snapshot_function(field: &str) -> Value {
    json!({"type":"function","name":"js","strict":false,
        "description":field,
        "parameters":{"type":"object","properties":{(field):{"type":"string"}},"required":[field],"additionalProperties":false}})
}

fn mcp_snapshot_batch(field: &str) -> Value {
    json!({"type":"additional_tools","tools":[{"type":"namespace","name":"mcp__cua_repl",
        "tools":[mcp_snapshot_function(field)]}]})
}

#[test]
fn mcp_snapshot_latest_definition_preserves_calls_siblings_and_compaction() {
    let mut old = mcp_snapshot_batch("old");
    let other = json!({"type":"function","name":"other","parameters":{"type":"object"}});
    old["tools"][0]["tools"]
        .as_array_mut()
        .unwrap()
        .push(other.clone());
    let call = json!({"type":"function_call","name":"js","namespace":"mcp__cua_repl","call_id":"c1","arguments":"{}"});
    let result = json!({"type":"function_call_output","call_id":"c1","output":"done"});
    let sealed = json!({"type":"compaction","encrypted_content":"synthetic_example"});
    let last = mcp_snapshot_batch("code");
    let mut req = json!({"model":"gpt-6.3-astra","input":[old,call,result,mcp_snapshot_batch("completion_summary"),sealed,last,last,{"role":"user","content":"ok"}]});
    for wire in [
        req.clone(),
        json!({"type":"response.create","response": req.clone()}),
    ] {
        let parsed = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&wire).unwrap(), &HeaderMap::new())
            .unwrap();
        assert_eq!(parsed.tools.len(), 2);
        let tool = parsed
            .tools
            .iter()
            .find(|t| t.name == "mcp__cua_repl__js")
            .unwrap();
        assert_eq!(
            tool.input_schema,
            mcp_snapshot_function("code")["parameters"]
        );
        assert_eq!(tool.namespace.as_deref(), Some("mcp__cua_repl"));
    }
    reconcile_mcp_snapshots(req.as_object_mut().unwrap());
    assert_eq!(req["input"][0]["tools"][0]["tools"], json!([other]));
    assert_eq!(req["input"][1], call);
    assert_eq!(req["input"][2], result);
    assert_eq!(req["input"][3], sealed);
    assert_eq!(req["input"][4], last);
    assert_eq!(req["input"].as_array().unwrap().len(), 6);
    let once = req.clone();
    reconcile_mcp_snapshots(req.as_object_mut().unwrap());
    assert_eq!(req, once);
}

#[test]
fn mcp_snapshot_same_batch_and_top_level_conflicts_still_fail() {
    let mut invalid = mcp_snapshot_batch("a");
    invalid["tools"][0]["tools"]
        .as_array_mut()
        .unwrap()
        .push(mcp_snapshot_function("b"));
    let old = mcp_snapshot_batch("old");
    let new = mcp_snapshot_batch("new");
    for req in [
        json!({"model":"gpt-6-astra","input":[invalid,new,{"role":"user","content":"x"}]}),
        json!({"model":"gpt-6-astra","tools":old["tools"],"input":[new,{"role":"user","content":"x"}]}),
        json!({"model":"gpt-6-astra","input":[{"type":"additional_tools","tool":mcp_snapshot_function("a")},{"type":"additional_tools","tool":mcp_snapshot_function("b")},{"role":"user","content":"x"}]}),
    ] {
        assert!(
            OpenAiResponsesWireParser
                .parse(&serde_json::to_vec(&req).unwrap(), &HeaderMap::new())
                .is_err()
        );
    }
}

#[test]
fn mcp_snapshot_singular_flat_and_namespaces_are_isolated() {
    let mut a = mcp_snapshot_function("a");
    a["name"] = json!("mcp__calendar__read");
    let mut b = a.clone();
    b["parameters"] = mcp_snapshot_function("b")["parameters"].clone();
    let mut other = mcp_snapshot_batch("x");
    other["tools"][0]["name"] = json!("mcp__second");
    let mut req = json!({"model":"gpt-6-astra","input":[{"type":"additional_tools","tool":a},other,mcp_snapshot_batch("a"),mcp_snapshot_batch("b"),{"type":"additional_tools","tools":[b]}, {"role":"user","content":"x"}]});
    let parsed = OpenAiResponsesWireParser
        .parse(&serde_json::to_vec(&req).unwrap(), &HeaderMap::new())
        .unwrap();
    assert_eq!(parsed.tools.len(), 3);
    reconcile_mcp_snapshots(req.as_object_mut().unwrap());
    assert_eq!(req["input"][0], other);
    assert_eq!(req["input"][1], mcp_snapshot_batch("b"));
    assert_eq!(req["input"][2]["tools"][0], b);
    let mut repeated = json!({"input":[mcp_snapshot_batch("a"),mcp_snapshot_batch("a")]});
    let original = repeated.clone();
    reconcile_mcp_snapshots(repeated.as_object_mut().unwrap());
    assert_eq!(repeated, original);
}

#[test]
fn message_start_emits_preamble_immediately() {
    let mut enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut out = BytesMut::new();
    enc.encode(
        FlatStreamEvent::MessageStart {
            message_id: "resp_fast_start".to_owned(),
            model: "gpt-5.4".to_owned(),
            role: FlatRole::Assistant,
        },
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out.to_vec()).unwrap();
    assert!(text.contains("event: response.created\n"));
    assert!(text.contains("event: response.in_progress\n"));
    assert!(text.contains("\"id\":\"resp_fast_start\""));

    // Subsequent text delta must NOT re-emit response.created.
    let mut out2 = BytesMut::new();
    enc.encode(
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "hi".to_owned(),
            phase: None,
        },
        &mut out2,
    )
    .unwrap();
    let text2 = String::from_utf8(out2.to_vec()).unwrap();
    assert!(!text2.contains("event: response.created\n"));
    assert!(text2.contains("event: response.output_text.delta\n"));
}

#[test]
fn native_thinking_start_emits_reasoning_item_immediately_without_duplicate_on_sealed() {
    let mut enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut out = BytesMut::new();
    enc.encode(
        FlatStreamEvent::MessageStart {
            message_id: "resp_rs_fast".to_owned(),
            model: "gpt-5.4".to_owned(),
            role: FlatRole::Assistant,
        },
        &mut out,
    )
    .unwrap();
    enc.encode(
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: Some("rs_native_1".to_owned()),
        },
        &mut out,
    )
    .unwrap();
    let after_start = String::from_utf8(out.to_vec()).unwrap();
    assert_eq!(
        after_start
            .matches("event: response.output_item.added\n")
            .count(),
        1
    );
    assert!(after_start.contains("\"id\":\"rs_native_1\""));
    assert!(after_start.contains("\"type\":\"reasoning\""));

    enc.encode(
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: Some("rs_native_1".to_owned()),
        },
        &mut out,
    )
    .unwrap();
    enc.encode(
        FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::ResponsesEncryptedContent {
                item_id: Some("rs_native_1".to_owned()),
                encrypted_content: "enc_blob".to_owned(),
                summary: vec!["thought".to_owned()],
            },
        },
        &mut out,
    )
    .unwrap();
    let full = String::from_utf8(out.to_vec()).unwrap();
    assert_eq!(
        full.matches("event: response.output_item.added\n").count(),
        1
    );
    assert_eq!(
        full.matches("event: response.output_item.done\n").count(),
        1
    );
    assert!(full.contains("\"encrypted_content\":\"enc_blob\""));
}

#[test]
fn cross_protocol_thinking_start_without_item_id_defers_output_item() {
    let mut enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut out = BytesMut::new();
    enc.encode(
        FlatStreamEvent::MessageStart {
            message_id: "msg_cross".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
            role: FlatRole::Assistant,
        },
        &mut out,
    )
    .unwrap();
    let before_thinking = out.len();
    enc.encode(
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: None,
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(out.len(), before_thinking);
}

/// What a session called ciphertext is kept for a limited time and in limited number.
#[test]
fn codex_named_ciphertext_is_bounded_and_stays_in_its_scope() {
    use super::{
        CODEX_NAMED_CIPHERTEXT_MAX_ENTRIES, CODEX_NAMED_CIPHERTEXT_TTL, CodexNamedCiphertext,
        codex_ciphertext_scope, codex_named_ciphertext,
    };
    let second = std::time::Duration::from_secs(1);
    let start = std::time::Instant::now();
    let mut table = CodexNamedCiphertext::default();
    table.insert("kept".into(), start);
    table.insert("idle".into(), start);
    let later = start + CODEX_NAMED_CIPHERTEXT_TTL - second;
    assert!(table.holds("kept", later) && table.holds("idle", later));
    // Use renews it, silence ends it.
    table.insert("kept".into(), later);
    assert!(table.holds("kept", later + second) && !table.holds("idle", later + second));
    for n in 0..CODEX_NAMED_CIPHERTEXT_MAX_ENTRIES {
        table.insert(n.to_string(), later);
    }
    assert!(!table.holds("kept", later) && table.holds("0", later));
    assert_eq!(table.seen.len(), CODEX_NAMED_CIPHERTEXT_MAX_ENTRIES);
    assert_eq!(table.order.len(), CODEX_NAMED_CIPHERTEXT_MAX_ENTRIES);

    let scope = codex_ciphertext_scope("key-1", "session-1");
    assert!(codex_named_ciphertext(&scope, "same words", true));
    assert!(codex_named_ciphertext(&scope, "same words", false));
    assert!(!codex_named_ciphertext(&scope, "other words", false));
    for (key, session) in [
        ("key-2", "session-1"),
        ("key-1", "session-2"),
        ("", "session-1"),
        ("key-1", ""),
    ] {
        let other = codex_ciphertext_scope(key, session);
        assert!(
            !codex_named_ciphertext(&other, "same words", false),
            "{key} {session}"
        );
    }
    // Without a scope nothing is kept.
    assert!(codex_ciphertext_scope("", "session-1").is_empty());
    assert!(codex_ciphertext_scope("key-1", "").is_empty());
    assert!(codex_named_ciphertext("", "unscoped words", true));
    assert!(!codex_named_ciphertext("", "unscoped words", false));
}
