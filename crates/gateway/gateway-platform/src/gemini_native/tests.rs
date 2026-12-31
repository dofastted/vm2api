use super::*;
use gateway_ir::{
    FlatItem, FlatResultCollector, FlatToolDef, NormalizedFlatRequest, RoutingFacts,
    SystemDirective, WireProtocol,
};
use std::sync::Arc;

mod media_options;

#[test]
fn gemini_native_keeps_pdf_inside_function_response_parts() {
    use crate::api_direct::GeminiApiDirectBuilder;
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::gemini::GeminiWireParser;

    let pdf = "JVBERi0xLjcKMSAwIG9iago8PCAvVHlwZSAvQ2F0YWxvZyA+PgplbmRvYmoKJSVFT0YK";
    let req = GeminiWireParser::new(Some("gemini-2.5-pro".to_owned()), false)
        .parse_normalized(
            &serde_json::to_vec(&json!({
                "contents": [
                    {"role": "user", "parts": [{"inlineData": {"mimeType": "application/pdf", "data": pdf}}]},
                    {"role": "model", "parts": [{"functionCall": {
                        "id": "call-1", "name": "lookup", "args": {}
                    }}]},
                    {"role": "model", "parts": [{"functionResponse": {
                        "id": "call-1",
                        "name": "lookup", "response": {"ok": true},
                        "parts": [{"inlineData": {"mimeType": "application/pdf", "data": pdf}}]
                    }}]}
                ]
            }))
            .unwrap(),
            &HeaderMap::new(),
        )
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));

    for target in [TargetChannel::GeminiCrag, TargetChannel::GoogleAiPlan] {
        let mut slot = SlotContext::new(target, "slot-pdf");
        slot.account_id = CompactString::const_new("acct-pdf");
        let built = GeminiNativeBuilder::default().fill(&draft, &slot).unwrap();
        let contents = &built.payload.contents;
        let top = contents[0]["parts"].as_array().unwrap();
        assert_eq!(top[0]["inlineData"]["mimeType"], "application/pdf");
        assert_eq!(top[0]["inlineData"]["data"], pdf);

        let function_response = contents
            .iter()
            .filter_map(|content| content["parts"].as_array())
            .flatten()
            .find_map(|part| part.get("functionResponse"))
            .expect("functionResponse must remain in the user turn");
        assert_eq!(
            function_response["parts"][0]["inlineData"]["mimeType"],
            "application/pdf"
        );
        assert_eq!(function_response["parts"][0]["inlineData"]["data"], pdf);
        assert_eq!(
            contents
                .iter()
                .filter_map(|content| content["parts"].as_array())
                .flatten()
                .filter(|part| part.get("functionResponse").is_some())
                .count(),
            1
        );
    }

    let direct = GeminiApiDirectBuilder::default()
        .fill(
            &draft,
            &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "slot-pdf"),
        )
        .unwrap();
    let direct_contents = &direct.payload.contents;
    let direct_function_response = direct_contents
        .iter()
        .filter_map(|content| content["parts"].as_array())
        .flatten()
        .find_map(|part| part.get("functionResponse"))
        .expect("direct functionResponse must remain in the user turn");
    assert_eq!(
        direct_function_response["parts"][0]["inlineData"]["data"],
        pdf
    );
}

#[test]
fn gemini_native_keeps_office_inside_function_response_parts() {
    let mime = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    let data = "UEsDBOFFICE-bytes-日本語😀";
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        false,
    ));
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Document,
            media_type: CompactString::const_new(mime),
            source: MediaSource::Base64 {
                data: data.to_owned(),
            },
            detail: None,
            filename: Some("报告-日本語😀.docx".to_owned()),
            context: None,
            citations: None,
            video_metadata: None,
            media_resolution: None,
            media_options: None,
        }),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call-office".to_owned(),
            name: "lookup".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "call-office".to_owned(),
            tool_name: Some("lookup".to_owned()),
            output_text: "办公数据 日本語 😀".to_owned(),
            attachments: vec![FlatMedia {
                kind: MediaKind::Document,
                media_type: CompactString::const_new(mime),
                source: MediaSource::Base64 {
                    data: data.to_owned(),
                },
                detail: None,
                filename: Some("报告-日本語😀.docx".to_owned()),
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
                media_options: None,
            }],
            is_error: false,
            loaded_tools: Vec::new(),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));

    for target in [TargetChannel::GeminiCrag, TargetChannel::GoogleAiPlan] {
        let mut slot = SlotContext::new(target, "slot-office");
        slot.account_id = CompactString::const_new("acct-office");
        let built = GeminiNativeBuilder::default().fill(&draft, &slot).unwrap();
        let all_parts = built
            .payload
            .contents
            .iter()
            .filter_map(|content| content["parts"].as_array())
            .flatten()
            .collect::<Vec<_>>();
        assert!(all_parts.iter().any(|part| {
            part["inlineData"]["mimeType"] == mime && part["inlineData"]["data"] == data
        }));
        let function_response = all_parts
            .iter()
            .find_map(|part| part.get("functionResponse"))
            .expect("Office tool result must remain in functionResponse");
        assert_eq!(
            function_response["parts"][0]["inlineData"]["mimeType"],
            mime
        );
        assert_eq!(function_response["parts"][0]["inlineData"]["data"], data);
        assert_eq!(
            all_parts
                .iter()
                .filter(|part| part["inlineData"]["mimeType"] == mime)
                .count(),
            1,
            "tool-result Office must not be emitted as a sibling part"
        );
    }
}

/// Production entry (Gemini / OpenAI Chat / OpenAI Responses wire -> `GeminiNativeBuilder`):
/// audio/video MIME aliases fold onto the Gemini set, Part-level `videoMetadata` /
/// `mediaResolution` survive, CRAG keeps `audio/*` + `video/*` `inlineData`, and CRAG turns a
/// remote reference into an explicit marker (CRAGGemini 400s on `fileData`) while non-CRAG
/// Gemini keeps `fileData`. Local file references never reach any outbound part.
#[test]
fn gemini_builder_carries_audio_video_parts_across_inbound_wires_and_channels() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::gemini::GeminiWireParser;
    use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let headers = HeaderMap::new();
    let gemini = GeminiWireParser::new(Some("gemini-3-flash".to_owned()), false)
        .parse_normalized(
            &serde_json::to_vec(&json!({"contents": [{"role": "user", "parts": [
                {"text": "describe"},
                {"inlineData": {"mimeType": "video/mov", "data": "AAAAGGZ0eXA="},
                 "videoMetadata": {"startOffset": "1.5s", "endOffset": "9s", "fps": 2},
                 "mediaResolution": {"level": "MEDIA_RESOLUTION_LOW"}},
                {"inline_data": {"mime_type": "audio/mpeg", "data": "SUQz"}},
                {"fileData": {"mimeType": "video/mp4", "fileUri": "https://e.test/clip.mp4"},
                 "video_metadata": {"start_offset": "3s"}}
            ]}]}))
            .unwrap(),
            &headers,
        )
        .unwrap();
    let chat = OpenAiChatWireParser
        .parse_normalized(
            &serde_json::to_vec(&json!({"model": "gemini-3-flash", "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "describe"},
                    {"type": "video_url", "video_url": {"url": "data:video/quicktime;base64,AAAAGGZ0eXA="},
                     "videoMetadata": {"startOffset": "1.5s", "endOffset": "9s", "fps": 2},
                     "mediaResolution": {"level": "MEDIA_RESOLUTION_LOW"}},
                    {"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}},
                    {"type": "video_url", "video_url": "https://e.test/clip.mp4",
                     "video_metadata": {"start_offset": "3s"}},
                    {"type": "audio_url", "audio_url": {"url": "file:///etc/passwd"}},
                    {"type": "video_url", "video_url": "/var/lib/secret.mp4"}
                ]}
            ]}))
            .unwrap(),
            &headers,
        )
        .unwrap();
    let responses = OpenAiResponsesWireParser
        .parse_normalized(
            &serde_json::to_vec(&json!({"model": "gemini-3-flash", "input": [
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "describe"},
                    {"type": "input_file", "filename": "a.mov", "file_data": "data:video/quicktime;base64,AAAAGGZ0eXA="},
                    {"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"},
                    {"type": "video_url", "video_url": {"url": "https://e.test/clip.mp4"},
                     "videoMetadata": {"startOffset": "3s"}},
                    {"type": "input_file", "file_url": "file:///etc/shadow"}
                ]}
            ]}))
            .unwrap(),
            &headers,
        )
        .unwrap();

    for (label, norm) in [("gemini", gemini), ("chat", chat), ("responses", responses)] {
        let draft = AttemptDraft::from_shared(Arc::new(norm));
        let mut crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        crag_ctx.account_id = CompactString::const_new("acct-1");
        let crag = GeminiNativeBuilder::default()
            .fill(&draft, &crag_ctx)
            .unwrap();
        let parts = crag.payload.contents[0]["parts"].as_array().unwrap();
        let rendered = serde_json::to_string(parts).unwrap();
        assert!(!rendered.contains("/etc/"), "{label}: local path leaked");
        assert!(
            !rendered.contains("secret.mp4"),
            "{label}: local path leaked"
        );
        assert_eq!(parts.len(), 4, "{label}: {rendered}");
        assert_eq!(
            parts[1]["inlineData"]["mimeType"], "video/quicktime",
            "{label}"
        );
        assert_eq!(parts[2]["inlineData"]["mimeType"], "audio/mp3", "{label}");
        assert_eq!(parts[2]["inlineData"]["data"], "SUQz", "{label}");
        // Published CRAGGemini 0.6.64 accepts these two historical Part-level hints.
        if label != "responses" {
            assert_eq!(
                parts[1]["videoMetadata"],
                json!({"startOffset": "1.5s", "endOffset": "9s", "fps": 2}),
                "{label}"
            );
            assert_eq!(
                parts[1]["mediaResolution"],
                json!({"level": "MEDIA_RESOLUTION_LOW"}),
                "{label}"
            );
        }
        assert!(
            parts[3].get("fileData").is_none(),
            "{label}: CRAG must not get fileData"
        );
        assert!(
            parts[3]["text"]
                .as_str()
                .is_some_and(|t| t.contains("https://e.test/clip.mp4") && t.contains("video/mp4")),
            "{label}: {}",
            parts[3]
        );

        let direct_ctx = SlotContext::new(TargetChannel::GoogleAiPlan, "slot-1");
        let direct = GeminiNativeBuilder::default()
            .fill(&draft, &direct_ctx)
            .unwrap();
        let dparts = direct.payload.contents[0]["parts"].as_array().unwrap();
        assert_eq!(
            dparts[1]["inlineData"]["mimeType"], "video/quicktime",
            "{label}"
        );
        if label != "responses" {
            assert_eq!(
                dparts[1]["videoMetadata"],
                json!({"startOffset": "1.5s", "endOffset": "9s", "fps": 2}),
                "{label}"
            );
            assert_eq!(
                dparts[1]["mediaResolution"],
                json!({"level": "MEDIA_RESOLUTION_LOW"}),
                "{label}"
            );
        }
        assert_eq!(
            dparts[3]["fileData"]["fileUri"], "https://e.test/clip.mp4",
            "{label}"
        );
        assert_eq!(dparts[3]["fileData"]["mimeType"], "video/mp4", "{label}");
        assert_eq!(
            dparts[3]["videoMetadata"],
            json!({"startOffset": "3s"}),
            "{label}"
        );
    }

    // Native Gemini `fileData` is not filtered by the wire parser, so the builder itself must
    // drop local file URIs on every channel (never forward `file://` as a `fileUri`).
    let local = GeminiWireParser::new(Some("gemini-3-flash".to_owned()), false)
        .parse_normalized(
            &serde_json::to_vec(&json!({"contents": [{"role": "user", "parts": [
                {"text": "see"},
                {"fileData": {"mimeType": "video/mp4", "fileUri": "file:///etc/passwd"}}
            ]}]}))
            .unwrap(),
            &headers,
        )
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(local));
    for channel in [TargetChannel::GeminiCrag, TargetChannel::GoogleAiPlan] {
        let mut ctx = SlotContext::new(channel, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");
        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let rendered = serde_json::to_string(&out.payload.contents).unwrap();
        assert!(!rendered.contains("/etc/passwd"), "{channel:?}: {rendered}");
    }
}

#[test]
fn builder_fills_craggemini_envelope_tool_response_object_thinking_and_none_tools() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "models/gemini-2.5-pro(high)",
        true,
    ));
    req.facts.session_key = Some("sess_42".to_owned());
    req.directives
        .push(SystemDirective::custom_leading("System rule A."));
    req.items.push(FlatItem::user_text(0, "Run ls"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call_1".to_owned(),
            name: "run_cmd".to_owned(),
            args_json: r#"{"cmd":"ls"}"#.to_owned(),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some(CompactString::const_new("acct-1")),
                DUMMY_THOUGHT_SIGNATURE,
            )),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("Let me check files".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some(CompactString::const_new("acct-1")),
                "valid_sig_xyz",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "call_1".to_owned(),
            tool_name: None,
            output_text: "README.md\nsrc/".to_owned(),
            attachments: vec![FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("image/png"),
                source: MediaSource::Base64 {
                    data: "iVBORw0KGgo=".to_owned(),
                },
                detail: None,
                filename: None,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
                media_options: None,
            }],
            is_error: false,
            loaded_tools: Vec::new(),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.tools.push(FlatToolDef::function(
        "run_cmd",
        Some("Executes command".to_owned()),
        json!({
            "type": "object",
            "properties": { "cmd": { "type": "string" } },
            "additionalProperties": false
        }),
    ));
    req.after_parse();

    // Force `tool_name = None` on the ToolResult in draft to test pure `call_id -> name` lookup
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    if let FlatBlock::ToolResult {
        ref mut tool_name, ..
    } = draft.items_mut()[3].block
    {
        *tool_name = None;
    }

    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");
    ctx.persona_preset = Some(CompactString::const_new("zero"));

    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    assert_eq!(
        out.endpoint_path.as_str(),
        "/internal/v1/accounts/acct-1/messages"
    );
    let env = out.transport_envelope.unwrap();
    assert_eq!(env["stream"], true);
    assert_eq!(env["system_prompt_mode"], "zero");
    let expected_cs_acct1 =
        derive_scoped_gemini_conversation_id(None, None, None, "acct-1", "sess_42");
    let expected_cs_acct2 =
        derive_scoped_gemini_conversation_id(None, None, None, "acct-2", "sess_42");
    assert!(expected_cs_acct1.starts_with("cs_"));
    assert_eq!(expected_cs_acct1.len(), 27);
    assert_ne!(expected_cs_acct1, expected_cs_acct2);
    assert_eq!(env["conversation_id"], expected_cs_acct1);
    assert_eq!(env["body"]["model"], "gemini-2.5-pro");

    // Gemini 2.5 maps implied `(high)` to `thinkingBudget: 16384` (not `thinkingLevel`)
    assert_eq!(
        env["body"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        16_384
    );
    assert!(
        env["body"]["generationConfig"]["thinkingConfig"]
            .get("thinkingLevel")
            .is_none()
    );

    // Model turn hoists `thought: true` to index 0; dummy signature stripped on `functionCall`
    let model_parts = env["body"]["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(model_parts[0]["thought"], true);
    assert_eq!(model_parts[0]["thoughtSignature"], "valid_sig_xyz");
    assert!(model_parts[1].get("thoughtSignature").is_none());

    // User tool result turn: non-empty `name: "run_cmd"`, `response` wrapped as JSON Object, sibling `inlineData`
    let user_parts = env["body"]["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(user_parts[0]["functionResponse"]["name"], "run_cmd");
    assert_eq!(
        user_parts[0]["functionResponse"]["response"],
        json!({ "result": "README.md\nsrc/" })
    );
    assert_eq!(user_parts[1]["inlineData"]["mimeType"], "image/png");

    // `ToolChoice::None` omits `tools` completely
    *draft.tool_choice_mut() = ToolChoice::None;
    let out_none = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    assert!(out_none.payload.tools.is_none());
    assert!(
        out_none.transport_envelope.unwrap()["body"]
            .get("tools")
            .is_none()
    );
}

#[test]
fn builder_maps_gemini_3_thinking_level_and_enforces_max_acp_prompt_bytes() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-3-pro",
        true,
    ));
    req.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(4096),
        display: None,
    };
    req.items.push(FlatItem::user_text(0, "a".repeat(1_024)));
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");

    let ok = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    let tc = &ok.payload.generation_config.unwrap()["thinkingConfig"];
    assert_eq!(tc["thinkingLevel"], "low");
    assert!(tc.get("thinkingBudget").is_none());

    // Enforce `max_acp_prompt_text_bytes` ceiling in `Reject` policy, while default `Truncate`
    // policy allows `> 190KB` prompts (`<= 4 MiB` OOM ceiling), omits `system_prompt_mode` when
    // `official_full`, and preserves sanitized CRAG image generation fields!
    let err = GeminiNativeBuilder::with_max_acp_prompt_text_bytes(512)
        .fill(&draft, &ctx)
        .unwrap_err();
    assert!(matches!(err, BuildError::InvalidDraft(_)));

    // Verify SHA-256 NIST vector ("abc")
    assert_eq!(
        sha256_hex_string(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let mut large_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-flash-image",
        true,
    ));
    large_req
        .items
        .push(FlatItem::user_text(0, "x".repeat(220_000)));
    large_req.passthrough.gemini_generation_config = Some(json!({
        "responseModalities": ["text", "image", "audio"],
        "imageConfig": { "aspectRatio": "16:9", "imageSize": "2k", "evil": 1 },
        "candidateCount": 4
    }));
    large_req.after_parse();
    let large_draft = AttemptDraft::from_shared(Arc::new(large_req));
    let crag_out = GeminiNativeBuilder::default()
        .fill(&large_draft, &ctx)
        .unwrap();
    let crag_env = crag_out.transport_envelope.unwrap();
    // `official_full` omits `system_prompt_mode` in envelope (`direct-client.mjs:393`)
    assert!(crag_env.get("system_prompt_mode").is_none());
    let gcfg = &crag_env["body"]["generationConfig"];
    assert_eq!(gcfg["responseModalities"], json!(["TEXT", "IMAGE"]));
    assert_eq!(
        gcfg["imageConfig"],
        json!({ "aspectRatio": "16:9", "imageSize": "2K" })
    );
    assert_eq!(gcfg["candidateCount"], 4);
}

#[test]
fn decoder_ignores_empty_candidate_keepalive_frames() {
    let keepalive = std::str::from_utf8(gateway_proto::keepalive::GEMINI_SSE_KEEPALIVE_FRAME)
        .unwrap()
        .trim()
        .trim_start_matches("data:")
        .trim()
        .to_owned();
    let real = [
        r#"{"responseId":"r1","candidates":[{"content":{"role":"model","parts":[{"text":"think","thought":true,"thoughtSignature":"sig1"}]},"index":0}]}"#,
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]},"index":0}]}"#,
        r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_ls","name":"ls","args":{"d":"."}}}]},"index":0}]}"#,
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"lo"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#,
    ];
    let decode = |with_keepalive: bool| {
        let mut dec = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut events = Vec::new();
        for line in real {
            if with_keepalive {
                dec.decode_chunk(None, &keepalive, &mut events).unwrap();
                dec.decode_chunk(None, &keepalive, &mut events).unwrap();
            }
            dec.decode_chunk(None, line, &mut events).unwrap();
        }
        if with_keepalive {
            dec.decode_chunk(None, &keepalive, &mut events).unwrap();
        }
        dec.finish(&mut events).unwrap();
        events
    };
    let with: Vec<_> = decode(true)
        .into_iter()
        .filter(|e| !matches!(e, FlatStreamEvent::KeepAlive))
        .collect();
    assert_eq!(with, decode(false));
    let mut collector = FlatResultCollector::new();
    collector.extend_events(with);
    let collected = collector.finish().unwrap();
    assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
    assert_eq!(collected.usage.output_tokens, Some(2));
    assert!(
        collected
            .blocks
            .iter()
            .any(|b| matches!(b, FlatBlock::ToolCall { name, .. } if name == "ls")),
        "{:?}",
        collected.blocks
    );
}

#[test]
fn decoder_handles_sse_and_json_array_streams_deducts_cached_tokens_and_rejects_missing_finish_reason()
 {
    // 1. Incremental JSON Array stream (`[{...},\r\n{...}]`) with thought, tool call, and cached usage
    let mut dec =
        GeminiUpstreamEventDecoder::new(Some(CompactString::const_new("acct-1")), "gemini-2.5-pro");
    let mut events = Vec::new();

    let part1 = r#"[{"responseId":"resp_1","modelVersion":"gemini-2.5-pro","candidates":[{"content":{"role":"model","parts":[{"text":"Thinking...","thought":true,"thoughtSignature":"sig_t1"}]}}]},"#;
    let part2 = "\r\n{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"mcp_crag_bash\",\"args\":{\"_client_toolSummary\":\"list\",\"cmd\":\"ls\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1000,\"cachedContentTokenCount\":600,\"candidatesTokenCount\":50,\"thoughtsTokenCount\":30}}]";

    dec.decode_chunk(None, part1, &mut events).unwrap();
    dec.decode_chunk(None, part2, &mut events).unwrap();
    dec.finish(&mut events).unwrap();

    let mut collector = FlatResultCollector::new();
    collector.extend_events(events);
    let collected = collector.finish().unwrap();

    assert_eq!(collected.message_id, "resp_1");
    assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
    // #22 Rule 6: input_tokens = 1000 - 600 = 400
    assert_eq!(collected.usage.input_tokens, Some(400));
    assert_eq!(collected.usage.cache_read_input_tokens, Some(600));
    assert_eq!(collected.usage.output_tokens, Some(80));
    assert_eq!(collected.usage.reasoning_tokens, Some(30));

    assert_eq!(collected.blocks.len(), 2);
    match &collected.blocks[1] {
        FlatBlock::ToolCall {
            name, args_json, ..
        } => {
            assert_eq!(name, "bash");
            let parsed: Value = serde_json::from_str(args_json).unwrap();
            assert_eq!(parsed["toolSummary"], "list");
            assert_eq!(parsed["cmd"], "ls");
        }
        other => panic!("expected ToolCall block, got {other:?}"),
    }

    // 2. Truncated SSE stream without `finishReason` MUST error in `finish()`
    let mut truncated_dec = GeminiUpstreamEventDecoder::default();
    let mut trunc_events = Vec::new();
    truncated_dec
        .decode_chunk(
            None,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"partial"}]}}]}"#,
            &mut trunc_events,
        )
        .unwrap();
    let err = truncated_dec.finish(&mut trunc_events).unwrap_err();
    assert!(matches!(err, DecodeError::MalformedFrame(_)));

    // 3. Trailing usage-only frame arriving AFTER `finishReason` frame must emit `Usage`
    //    BEFORE `Stop` so live `AnthropicStreamEncoder` / `GeminiStreamEncoder` include final tokens.
    let mut trailing_dec =
        GeminiUpstreamEventDecoder::new(Some(CompactString::const_new("acct-2")), "gemini-3-pro");
    let mut trailing_events = Vec::new();
    trailing_dec
        .decode_chunk(
            None,
            r#"{"responseId":"resp_2","modelVersion":"gemini-3-pro","candidates":[{"content":{"role":"model","parts":[{"text":"Done."}]},"finishReason":"STOP"}]}"#,
            &mut trailing_events,
        )
        .unwrap();
    trailing_dec
        .decode_chunk(
            None,
            r#"{"usageMetadata":{"promptTokenCount":500,"cachedContentTokenCount":300,"candidatesTokenCount":25,"thoughtsTokenCount":15}}"#,
            &mut trailing_events,
        )
        .unwrap();
    trailing_dec.finish(&mut trailing_events).unwrap();

    let u_pos = trailing_events
        .iter()
        .position(|e| matches!(e, FlatStreamEvent::Usage(_)))
        .expect("expected Usage event");
    let s_pos = trailing_events
        .iter()
        .position(|e| matches!(e, FlatStreamEvent::Stop { .. }))
        .expect("expected Stop event");
    assert!(u_pos < s_pos, "Usage ({u_pos}) must precede Stop ({s_pos})");

    use bytes::BytesMut;
    use gateway_proto::wire::ClientStreamEncoder;
    use gateway_proto::wire::anthropic::AnthropicStreamEncoder;
    use gateway_proto::wire::gemini::GeminiStreamEncoder;

    let mut anth_enc = AnthropicStreamEncoder::new();
    let mut anth_out = BytesMut::new();
    let mut gem_enc = GeminiStreamEncoder::new(true);
    let mut gem_out = BytesMut::new();
    for ev in &trailing_events {
        anth_enc.encode(ev.clone(), &mut anth_out).unwrap();
        gem_enc.encode(ev.clone(), &mut gem_out).unwrap();
    }
    anth_enc.finish(&mut anth_out).unwrap();
    gem_enc.finish(&mut gem_out).unwrap();

    let anth_sse = std::str::from_utf8(&anth_out).unwrap();
    assert!(
        anth_sse.contains("\"input_tokens\":200")
            && anth_sse.contains("\"cache_read_input_tokens\":300")
            && anth_sse.contains("\"output_tokens\":40"),
        "AnthropicStreamEncoder must encode trailing Gemini usageMetadata: {anth_sse}"
    );
    let gem_sse = std::str::from_utf8(&gem_out).unwrap();
    assert!(
        gem_sse.contains("\"promptTokenCount\":500")
            && gem_sse.contains("\"cachedContentTokenCount\":300")
            && gem_sse.contains("\"candidatesTokenCount\":25")
            && gem_sse.contains("\"thoughtsTokenCount\":15"),
        "GeminiStreamEncoder must encode trailing Gemini usageMetadata: {gem_sse}"
    );

    // 4. Zero-thought pure-text Gemini response carrying `thoughtSignature` decoded through
    //    `GeminiUpstreamEventDecoder` -> `AnthropicStreamEncoder` must end with `text` and NOT
    //    append a trailing empty `thinking` block (#4159).
    let mut zt_dec =
        GeminiUpstreamEventDecoder::new(Some(CompactString::const_new("acct-2")), "gemini-3-pro");
    let mut zt_events = Vec::new();
    zt_dec
        .decode_chunk(
            None,
            r#"{"responseId":"resp_zt_4159","modelVersion":"gemini-3-pro","candidates":[{"content":{"role":"model","parts":[{"text":"44","thoughtSignature":"CiQBIx_real_gemini_zero_thought_sig_4159"}]},"finishReason":"STOP"}]}"#,
            &mut zt_events,
        )
        .unwrap();
    zt_dec.finish(&mut zt_events).unwrap();
    assert!(
        zt_events
            .iter()
            .any(|e| matches!(e, FlatStreamEvent::TextSignature { .. })),
        "GeminiUpstreamEventDecoder must emit TextSignature for zero-thought signed text part"
    );
    let mut zt_anth_enc = AnthropicStreamEncoder::new();
    let mut zt_anth_out = BytesMut::new();
    for ev in zt_events {
        zt_anth_enc.encode(ev, &mut zt_anth_out).unwrap();
    }
    zt_anth_enc.finish(&mut zt_anth_out).unwrap();
    let zt_anth_sse = std::str::from_utf8(&zt_anth_out).unwrap();
    assert!(
        zt_anth_sse.contains("\"type\":\"text_delta\",\"text\":\"44\"")
            || zt_anth_sse.contains("\"text\":\"44\",\"type\":\"text_delta\""),
        "Anthropic SSE must contain text_delta 44: {zt_anth_sse}"
    );
    assert!(
        !zt_anth_sse.contains("\"type\":\"thinking\"")
            && !zt_anth_sse.contains("\"type\":\"signature_delta\""),
        "Zero-thought pure-text Gemini->Anthropic SSE must not append a trailing empty thinking block: {zt_anth_sse}"
    );

    // 5. CRAGGemini OAuth trailing `{"thought":true,"text":"","thoughtSignature":...}` after text
    //    must NOT emit a trailing empty `thinking` block in either streaming SSE or non-streaming JSON (#4159).
    use gateway_ir::FlatResultCollector;
    use gateway_proto::wire::ClientResponseRenderer;
    use gateway_proto::wire::anthropic::AnthropicResponseRenderer;
    let mut crag_dec = GeminiUpstreamEventDecoder::new(
        Some(CompactString::const_new("acct-crag-4159")),
        "gemini-3-pro",
    );
    let mut crag_events = Vec::new();
    crag_dec
        .decode_chunk(
            None,
            r#"{"responseId":"resp_crag_4159","modelVersion":"gemini-3-pro","candidates":[{"content":{"role":"model","parts":[{"text":"44"},{"thought":true,"text":"","thoughtSignature":"CiQBIx_craggemini_trailing_thought_sig_4159"}]},"finishReason":"STOP"}]}"#,
            &mut crag_events,
        )
        .unwrap();
    crag_dec.finish(&mut crag_events).unwrap();
    let mut crag_enc = AnthropicStreamEncoder::new();
    let mut crag_out = BytesMut::new();
    let mut crag_collector = FlatResultCollector::new();
    for ev in crag_events {
        crag_collector.push(ev.clone());
        crag_enc.encode(ev, &mut crag_out).unwrap();
    }
    crag_enc.finish(&mut crag_out).unwrap();
    let crag_sse = std::str::from_utf8(&crag_out).unwrap();
    assert!(
        crag_sse.contains("\"type\":\"text_delta\",\"text\":\"44\"")
            || crag_sse.contains("\"text\":\"44\",\"type\":\"text_delta\""),
        "CRAGGemini->Anthropic SSE must contain text_delta 44: {crag_sse}"
    );
    assert!(
        !crag_sse.contains("\"type\":\"thinking\"")
            && !crag_sse.contains("\"type\":\"signature_delta\""),
        "CRAGGemini->Anthropic SSE must not append trailing empty thinking block: {crag_sse}"
    );
    let crag_rendered = AnthropicResponseRenderer
        .render(&crag_collector.finish().unwrap())
        .unwrap();
    let crag_json: Value = serde_json::from_slice(&crag_rendered.body).unwrap();
    let crag_content = crag_json["content"].as_array().unwrap();
    assert_eq!(
        crag_content.len(),
        1,
        "CRAGGemini->Anthropic JSON must contain only [text]: {crag_json}"
    );
    assert_eq!(crag_content[0]["type"], "text");
    assert_eq!(crag_content[0]["text"], "44");
}

#[test]
fn decoder_preserves_signature_arriving_after_anthropic_tool_use_4159() {
    use bytes::BytesMut;
    use gateway_proto::wire::anthropic::{AnthropicResponseRenderer, AnthropicStreamEncoder};
    use gateway_proto::wire::{ClientResponseRenderer, ClientStreamEncoder};

    for thought in [false, true] {
        let signature = "CiQBIx_gemini_late_tool_turn_signature_4159";
        let mut decoder = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-late-sig-4159")),
            "gemini-3-pro",
        );
        let frame = json!({
            "responseId": "resp_late_sig_4159",
            "candidates": [{
                "content": { "role": "model", "parts": [
                    { "text": "Checking" },
                    { "functionCall": { "name": "lookup", "args": { "key": "demo" } } },
                    { "thought": thought, "text": "", "thoughtSignature": signature }
                ] },
                "finishReason": "STOP"
            }]
        });
        let mut events = Vec::new();
        decoder
            .decode_chunk(None, &frame.to_string(), &mut events)
            .unwrap();
        decoder.finish(&mut events).unwrap();

        let mut encoder = AnthropicStreamEncoder::new();
        let mut collector = FlatResultCollector::new();
        let mut buffer = BytesMut::new();
        for event in events {
            collector.push(event.clone());
            encoder.encode(event, &mut buffer).unwrap();
        }
        encoder.finish(&mut buffer).unwrap();
        let rendered = AnthropicResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let response: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(response["content"][0]["signature"], signature);
        assert_eq!(response["stop_reason"], "tool_use");

        let sse = std::str::from_utf8(&buffer).unwrap();
        let (_, after_tool) = sse
            .split_once("\"type\":\"tool_use\"")
            .expect("streamed tool_use");
        let (before_stop, _) = after_tool
            .split_once("\"stop_reason\":\"tool_use\"")
            .expect("streamed stop_reason");
        assert!(
            before_stop.contains(signature),
            "missing late signature: {sse}"
        );
        assert_eq!(sse.matches(signature).count(), 1);
    }
}

#[test]
fn builder_preserves_compaction_summaries_and_isolates_compact_turns() {
    let enc = gateway_proto::wire::openai_responses::encode_compaction_summary(
        "Prior checkpoint summary",
    );
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gemini-2.5-pro",
        false,
    ));
    req.facts.session_key = Some("sess_cmp_1".to_owned());
    req.items.push(FlatItem::user_text(0, "Earlier request"));
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::OpenAiResponses,
                payload: json!({
                    "type": "compaction",
                    "encrypted_content": enc,
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "compactionSummary",
                    "shortSummary": "OMP delta checkpoint",
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.tools.push(FlatToolDef::function(
        "bash",
        Some("Run shell".to_owned()),
        json!({ "type": "object", "properties": {} }),
    ));
    req.after_parse();

    let shared = Arc::new(req);
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");

    // 1. Explicit `/responses/compact` route with raw history ending in model turn
    let mut draft_route = AttemptDraft::from_shared(Arc::clone(&shared));
    draft_route
        .passthrough_mut()
        .extra_fields
        .insert("is_compact".to_owned(), Value::Bool(true));
    draft_route
        .passthrough_mut()
        .extra_fields
        .insert("is_responses_compact_route".to_owned(), Value::Bool(true));
    draft_route
        .passthrough_mut()
        .extra_fields
        .insert("body_is_compact".to_owned(), Value::Bool(false));

    let out_route = GeminiNativeBuilder::default()
        .fill(&draft_route, &ctx)
        .unwrap();
    assert_eq!(
        out_route.endpoint_path.as_str(),
        "/internal/v1/accounts/acct-1/responses/compact"
    );
    assert_eq!(
        out_route
            .headers
            .get("x-craggemini-compact")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        out_route
            .headers
            .get("x-craggemini-session-ephemeral")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let env_route = out_route.transport_envelope.unwrap();
    assert!(env_route.get("conversation_id").is_none());
    assert!(env_route["body"].get("tools").is_none());
    let contents = env_route["body"]["contents"].as_array().unwrap();
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[1]["parts"][0]["text"], "Prior checkpoint summary");
    assert_eq!(contents[1]["parts"][1]["text"], "OMP delta checkpoint");
    assert_eq!(contents[2]["role"], "user");
    assert!(
        contents[2]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("context checkpoint compaction")
    );

    // 2. Non-route compact turn (e.g. Claude Code / OMP header on `/v1/messages`)
    let mut draft_hdr = AttemptDraft::from_shared(shared);
    draft_hdr
        .passthrough_mut()
        .extra_fields
        .insert("is_compact".to_owned(), Value::Bool(true));
    draft_hdr
        .passthrough_mut()
        .extra_fields
        .insert("is_responses_compact_route".to_owned(), Value::Bool(false));
    draft_hdr
        .passthrough_mut()
        .extra_fields
        .insert("body_is_compact".to_owned(), Value::Bool(true));
    let out_hdr = GeminiNativeBuilder::default()
        .fill(&draft_hdr, &ctx)
        .unwrap();
    assert_eq!(
        out_hdr.endpoint_path.as_str(),
        "/internal/v1/accounts/acct-1/messages"
    );
    assert_eq!(
        out_hdr
            .headers
            .get("x-craggemini-compact")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let env_hdr = out_hdr.transport_envelope.unwrap();
    assert!(env_hdr.get("conversation_id").is_none());
    assert!(env_hdr["body"].get("tools").is_none());
}

#[test]
fn gemini_token_quota_and_context_overflow_encode_distinct_chat_errors() {
    use gateway_proto::wire::{ClientStreamEncoder, openai_chat::OpenAiChatStreamEncoder};
    for (code, status, message, expected) in [
        (
            429,
            "RESOURCE_EXHAUSTED",
            "Token count per minute quota exceeded",
            "rate_limit_error",
        ),
        (
            400,
            "INVALID_ARGUMENT",
            "The input token count (9000) exceeds the maximum number of tokens allowed (8000)",
            "context_length_exceeded",
        ),
    ] {
        let raw = json!({"error": {"code":code,"status":status,"message":message}});
        let mut events = Vec::new();
        GeminiUpstreamEventDecoder::default()
            .decode_chunk(Some("error"), &raw.to_string(), &mut events)
            .unwrap();
        let mut buf = bytes::BytesMut::new();
        OpenAiChatStreamEncoder::new()
            .encode(events.pop().unwrap(), &mut buf)
            .unwrap();
        let wire = std::str::from_utf8(&buf).unwrap();
        assert!(wire.contains(expected), "{wire}");
    }
}

#[test]
fn gemini_decoder_handles_craggemini_raw_envelope_sse_errors() {
    // CRAGGemini OutputProtocol::RawEnvelope puts a string in `error`, a string in `code`,
    // and numeric HTTP status in `status` / `upstream_status`.
    let mut dec = GeminiUpstreamEventDecoder::default();
    let mut events = Vec::new();
    let raw = r#"{"code":"gemini_quota_exhausted","error":"Individual quota reached. Resets in 157h.","status":429,"upstream_status":429,"message":"Individual quota reached. Resets in 157h."}"#;
    dec.decode_chunk(Some("error"), raw, &mut events).unwrap();
    match events.as_slice() {
        [FlatStreamEvent::Error(ce)] => {
            assert_eq!(ce.status, 429);
            assert_eq!(ce.code.as_str(), "gemini_quota_exhausted");
            assert_eq!(ce.message, "Individual quota reached. Resets in 157h.");
            assert!(ce.retryable);
        }
        other => panic!("expected single Error event, got {other:?}"),
    }

    // Explicit `cooldown_fast_fail: true` JSON flag without cooldown phrasing maps code cleanly.
    let mut dec_cd = GeminiUpstreamEventDecoder::default();
    let mut cd_events = Vec::new();
    let raw_cd = r#"{"code":"gemini_quota_exhausted","cooldown_fast_fail":true,"upstream_status":429,"error":"cooling down"}"#;
    dec_cd
        .decode_chunk(Some("error"), raw_cd, &mut cd_events)
        .unwrap();
    match cd_events.as_slice() {
        [FlatStreamEvent::Error(ce)] => {
            assert_eq!(ce.status, 429);
            assert_eq!(ce.code.as_str(), "cooldown_fast_fail");
            assert_eq!(ce.message, "cooling down");
            assert!(ce.retryable);
        }
        other => panic!("expected single Error event, got {other:?}"),
    }

    // Object-shaped SSE error frames must not let generic `type`/`status` shadow exempt 429 codes.
    for (raw_obj, expected_code) in [
        (
            r#"{"error":{"type":"rate_limit_error","code":"cooldown_fast_fail","status":429,"message":"cooling down"}}"#,
            "cooldown_fast_fail",
        ),
        (
            r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","upstream_code":"pool_exhausted","message":"busy"}}"#,
            "pool_exhausted",
        ),
        (
            r#"{"code":"cooldown_fast_fail","error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"cooling down"}}"#,
            "cooldown_fast_fail",
        ),
        (
            r#"{"code":"gemini_quota_exhausted","worker_code":"session_queue_timeout","status":429,"error":"queue full"}"#,
            "session_queue_timeout",
        ),
    ] {
        let mut dec_ex = GeminiUpstreamEventDecoder::default();
        let mut ex_events = Vec::new();
        dec_ex
            .decode_chunk(Some("error"), raw_obj, &mut ex_events)
            .unwrap();
        match ex_events.as_slice() {
            [FlatStreamEvent::Error(ce)] => {
                assert_eq!(ce.status, 429, "raw={raw_obj}");
                assert_eq!(ce.code.as_str(), expected_code, "raw={raw_obj}");
                assert!(ce.retryable, "raw={raw_obj}");
            }
            other => panic!("expected single Error event for {raw_obj}, got {other:?}"),
        }
    }
}

#[test]
fn builder_drops_waf_stripped_after_item_and_official_harness_without_double_prompt() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    ));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(gateway_ir::OfficialHarnessKind::AgyCliIdentity),
        role_hint: gateway_ir::DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: "<identity>You are Antigravity, designed by Google Deepmind.</identity>".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.directives
        .push(SystemDirective::custom_leading("Custom instruction kept."));
    // Empty after WAF strip + empty `<system-reminder>` + explicit OfficialHarness AfterItem
    // + valid non-empty Custom AfterItem (placed after assistant item 1 so `after_parse` preserves mid-turn split).
    req.items.push(FlatItem::user_text(0, "Hello"));
    req.items
        .push(FlatItem::assistant_text(1, "Assistant reply."));
    req.items.push(FlatItem::user_text(2, "Follow-up"));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: gateway_ir::DirectiveRole::Developer,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: "   ".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: gateway_ir::DirectiveRole::Developer,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: "<system-reminder>   </system-reminder>".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(
            gateway_ir::OfficialHarnessKind::TopSystemBoilerplate,
        ),
        role_hint: gateway_ir::DirectiveRole::System,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: "You are Claude Code, Anthropic's official CLI for Claude.".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: gateway_ir::DirectiveRole::Developer,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: "Custom mid-turn developer note.".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");

    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    let sys_parts = out
        .payload
        .system_instruction
        .as_ref()
        .and_then(|s| s["parts"].as_array())
        .unwrap();
    assert_eq!(sys_parts.len(), 1);
    assert_eq!(sys_parts[0]["text"], "Custom instruction kept.");

    // `AfterItem(1)` non-empty custom note attaches as `<system-reminder>` in `"user"` role after `model`,
    // merged cleanly before Turn 2 user text; stripped/empty/OfficialHarness `AfterItem` directives are absent!
    let parts = out.payload.contents[2]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(
        parts[0]["text"],
        "<system-reminder>\nCustom mid-turn developer note.\n</system-reminder>"
    );
    assert_eq!(parts[1]["text"], "Follow-up");
}

#[test]
fn builder_omits_system_prompt_mode_when_acp_admission_v1_supported_and_honors_pool_zero_inject() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req.directives
        .push(SystemDirective::custom_leading("Caller system."));
    req.items.push(FlatItem::user_text(0, "Hi"));
    req.passthrough.extra_fields.insert(
        "pool_prompt_mode".to_owned(),
        Value::String("zero_inject".to_owned()),
    );
    req.after_parse();

    // 1. Legacy slot (no `acp_admission_v1`) + `pool_prompt_mode: "zero_inject"` -> emits `system_prompt_mode: "zero"`
    let draft_legacy = AttemptDraft::from_shared(Arc::new(req.clone()));
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");
    let out_legacy = GeminiNativeBuilder::default()
        .fill(&draft_legacy, &ctx)
        .unwrap();
    assert_eq!(
        out_legacy.transport_envelope.unwrap()["system_prompt_mode"],
        "zero"
    );

    // 2. `acp_admission_v1 = true` via `target_protocol_capabilities` -> MUST omit `system_prompt_mode` even in `"zero"`!
    let mut draft_acp = AttemptDraft::from_shared(Arc::new(req));
    draft_acp.passthrough_mut().extra_fields.insert(
        "target_protocol_capabilities".to_owned(),
        json!({ "acp_admission_v1": true }),
    );
    ctx.persona_preset = Some(CompactString::const_new("zero"));
    let out_acp = GeminiNativeBuilder::default()
        .fill(&draft_acp, &ctx)
        .unwrap();
    assert!(
        out_acp
            .transport_envelope
            .unwrap()
            .get("system_prompt_mode")
            .is_none()
    );
}

#[test]
fn craggemini_emits_conversation_id_and_header_for_stateless_scheduler_session() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req.items.push(FlatItem::user_text(
        0,
        "Analyze the Rust scheduler sticky routing state machine in detail.",
    ));
    req.passthrough.extra_fields.insert(
        "scheduler_session_id".to_owned(),
        Value::String("99999999-8888-4777-8666-555555555555".to_owned()),
    );
    req.passthrough.extra_fields.insert(
        "pool_id".to_owned(),
        Value::String("__virtual_gemini__".to_owned()),
    );
    req.passthrough
        .extra_fields
        .insert("api_key_id".to_owned(), Value::String("key_abc".to_owned()));
    req.passthrough.extra_fields.insert(
        "owner_scope".to_owned(),
        Value::String("user:u_1".to_owned()),
    );
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req.clone()));
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "gemini-slot-1");
    ctx.account_id = CompactString::const_new("acct-gem-1");

    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    let expected_conv_id = derive_scoped_gemini_conversation_id(
        Some("user:u_1"),
        Some("__virtual_gemini__"),
        Some("key_abc"),
        "acct-gem-1",
        "99999999-8888-4777-8666-555555555555",
    );
    assert!(expected_conv_id.starts_with("cs_"));
    assert_eq!(expected_conv_id.len(), 27);
    assert_eq!(
        out.transport_envelope
            .as_ref()
            .and_then(|e| e.get("conversation_id"))
            .and_then(Value::as_str),
        Some(expected_conv_id.as_str()),
        "stateless Gemini must transmit conversation_id in envelope"
    );
    assert_eq!(
        out.headers
            .get("x-craggemini-conversation-id")
            .and_then(|v| v.to_str().ok()),
        Some(expected_conv_id.as_str()),
        "stateless Gemini must transmit matching X-Craggemini-Conversation-Id header"
    );
    assert_eq!(
        out.headers
            .get("x-craggemini-provider-result")
            .and_then(|v| v.to_str().ok()),
        Some("1"),
    );

    // Ephemeral short probe must set `X-Craggemini-Session-Ephemeral: 1` and omit conversation_id.
    let mut probe_draft = AttemptDraft::from_shared(Arc::new(req));
    probe_draft
        .passthrough_mut()
        .extra_fields
        .insert("is_ephemeral_probe".to_owned(), Value::Bool(true));
    let out_probe = GeminiNativeBuilder::default()
        .fill(&probe_draft, &ctx)
        .unwrap();
    assert_eq!(
        out_probe
            .headers
            .get("x-craggemini-session-ephemeral")
            .and_then(|v| v.to_str().ok()),
        Some("1"),
    );
    assert!(
        out_probe
            .headers
            .get("x-craggemini-conversation-id")
            .is_none()
    );
    assert!(
        out_probe
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("conversation_id"))
            .is_none()
    );
}

#[test]
fn builder_preserves_downgraded_custom_system_from_mixed_agy_while_dropping_pure_official_harness()
{
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    ));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(gateway_ir::OfficialHarnessKind::AgyCliIdentity),
        role_hint: gateway_ir::DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: "<identity>You are Antigravity, designed by Google Deepmind.</identity>".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.directives
        .push(SystemDirective::custom_leading("CUSTOM_KEEP_JSON_RULE"));
    req.items.push(FlatItem::user_text(0, "Hello"));
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");

    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    let sys_parts = out
        .payload
        .system_instruction
        .as_ref()
        .and_then(|s| s["parts"].as_array())
        .unwrap();
    assert_eq!(sys_parts.len(), 1);
    assert_eq!(sys_parts[0]["text"], "CUSTOM_KEEP_JSON_RULE");
}

#[test]
fn crag_builder_omits_synthetic_auto_call_ids_but_preserves_explicit_call_ids() {
    // 1. Inbound Gemini SDK omitting `functionCall.id` / `functionResponse.id`:
    //    `after_parse()` pairs internally via `call_auto_1`, which MUST NOT leak onto wire
    //    so CRAGGemini `resume.rs` takes the `!has_any_call_id` name-match `ToolContinuation` path!
    let mut req_no_id = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-4-hydrogen",
        true,
    ));
    req_no_id.tools.push(FlatToolDef::function(
        "exec_command",
        Some("Run command".to_owned()),
        json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
    ));
    req_no_id
        .items
        .push(FlatItem::user_text(0, "Fix CLIXML stderr decoding"));
    req_no_id.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: String::new(),
            name: "exec_command".to_owned(),
            args_json: r#"{"cmd":"ls"}"#.to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_no_id.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: String::new(),
            tool_name: Some("exec_command".to_owned()),
            output_text: "src/main.rs".to_owned(),
            attachments: Vec::new(),
            is_error: false,
            loaded_tools: Vec::new(),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_no_id.after_parse();
    assert!(
        matches!(&req_no_id.items[1].block, FlatBlock::ToolCall { call_id, .. } if call_id == "call_auto_1")
    );

    let draft = AttemptDraft::from_shared(Arc::new(req_no_id));
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");
    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();

    let fc = &out.payload.contents[1]["parts"][0]["functionCall"];
    let fr = &out.payload.contents[2]["parts"][0]["functionResponse"];
    assert_eq!(fc["name"], "exec_command");
    assert!(
        fc.get("id").is_none(),
        "synthetic call_auto_1 MUST NOT be emitted on functionCall.id: {fc}"
    );
    assert_eq!(fr["name"], "exec_command");
    assert!(
        fr.get("id").is_none(),
        "synthetic call_auto_1 MUST NOT be emitted on functionResponse.id: {fr}"
    );

    // 2. Explicit upstream `call_<uuid32>` ID MUST be preserved verbatim for exact-ID ToolContinuation.
    let mut req_with_id = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-4-hydrogen",
        true,
    ));
    req_with_id
        .items
        .push(FlatItem::user_text(0, "Inspect repo"));
    req_with_id.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call_0123456789abcdef0123456789abcdef".to_owned(),
            name: "exec_command".to_owned(),
            args_json: r#"{"cmd":"pwd"}"#.to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_with_id.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "call_0123456789abcdef0123456789abcdef".to_owned(),
            tool_name: Some("exec_command".to_owned()),
            output_text: "/app".to_owned(),
            attachments: Vec::new(),
            is_error: false,
            loaded_tools: Vec::new(),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_with_id.after_parse();
    let draft_id = AttemptDraft::from_shared(Arc::new(req_with_id));
    let out_id = GeminiNativeBuilder::default()
        .fill(&draft_id, &ctx)
        .unwrap();
    assert_eq!(
        out_id.payload.contents[1]["parts"][0]["functionCall"]["id"],
        "call_0123456789abcdef0123456789abcdef"
    );
    assert_eq!(
        out_id.payload.contents[2]["parts"][0]["functionResponse"]["id"],
        "call_0123456789abcdef0123456789abcdef"
    );
}

#[test]
fn crag_long_tools_and_special_char_names_round_trip_without_collision() {
    let long_a = "mcp__very_long_enterprise_server_name__execute_complex_database_migration_alpha";
    let long_b = "mcp__very_long_enterprise_server_name__execute_complex_database_migration_beta";
    let dotted = "ns.tool:v1";
    let digit_lead = "123_runner";

    let mut used = std::collections::HashSet::new();
    let wire_a = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
        long_a,
        gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
        Some(&mut used),
    );
    let wire_b = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
        long_b,
        gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
        Some(&mut used),
    );
    let wire_dot = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
        dotted,
        gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
        Some(&mut used),
    );
    let wire_num = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
        digit_lead,
        gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
        Some(&mut used),
    );

    for w in [&wire_a, &wire_b, &wire_dot, &wire_num] {
        assert!(w.len() <= 55, "wire name exceeds 55B CRAGGemini limit: {w}");
        assert!(
            w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "wire name must match agy ^[A-Za-z_][A-Za-z0-9_-]*$: {w}"
        );
    }
    assert_ne!(
        wire_a, wire_b,
        "long tools sharing 60B prefix must hash-disambiguate"
    );
    assert_eq!(wire_dot, "ns_tool_v1");
    assert_eq!(wire_num, "_x_123_runner");

    let mut id_map = AttemptIdMap::new();
    id_map.record_tool_name(long_a, &wire_a);
    id_map.record_tool_name(long_b, &wire_b);
    id_map.record_tool_name(dotted, &wire_dot);
    id_map.record_tool_name(digit_lead, &wire_num);

    // Upstream decoder must strip all CRAG MCP/namespace prefixes and restore exact original names.
    for (upstream_wire, expected_client) in [
        (format!("mcp_crag_{wire_a}"), long_a),
        (format!("mcp__crag__{wire_b}"), long_b),
        (format!("mcp_craggemini_{wire_dot}"), dotted),
        (
            format!("mcp__craggemini__default_api:{wire_num}"),
            digit_lead,
        ),
    ] {
        let mut dec = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-1")),
            "gemini-4-hydrogen",
        )
        .with_id_map(id_map.clone());
        let sse = format!(
            "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"functionCall\":{{\"id\":\"call_abc\",\"name\":\"{upstream_wire}\",\"args\":{{}}}}}}]}},\"finishReason\":\"STOP\"}}]}}\n\n"
        );
        let mut events = Vec::new();
        dec.decode_chunk(None, &sse, &mut events).unwrap();
        dec.finish(&mut events).unwrap();
        let called_name = events
            .iter()
            .find_map(|e| match e {
                FlatStreamEvent::ToolCallStart { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .expect("expected ToolCallStart");
        assert_eq!(called_name, expected_client);
    }
}

#[test]
fn builder_prefers_explicit_continuation_conversation_id_over_ephemeral_and_seed() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-3-pro",
        true,
    ));
    req.facts.session_key = Some("sess_should_not_override".to_owned());
    req.items.push(FlatItem::user_text(0, "continue"));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    draft.passthrough_mut().extra_fields.insert(
        "gemini_continuation_conversation_id".to_owned(),
        Value::String("conv_existing_42".to_owned()),
    );
    draft
        .passthrough_mut()
        .extra_fields
        .insert("is_ephemeral_probe".to_owned(), Value::Bool(true));

    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");
    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();

    assert_eq!(
        out.headers
            .get("x-craggemini-conversation-id")
            .and_then(|v| v.to_str().ok()),
        Some("conv_existing_42")
    );
    assert!(
        out.headers.get("x-craggemini-session-ephemeral").is_none(),
        "continuation turn must not emit ephemeral session header"
    );
    assert_eq!(
        out.transport_envelope
            .as_ref()
            .and_then(|e| e.get("conversation_id"))
            .and_then(Value::as_str),
        Some("conv_existing_42")
    );
}

#[test]
fn decoder_captures_provider_result_headers_sse_craggemini_meta_and_tool_calls() {
    // 1. HTTP response headers (`x-kin-provider-result` + `x-craggemini-conversation-id`)
    let mut dec_hdr =
        GeminiUpstreamEventDecoder::new(Some(CompactString::const_new("acct-1")), "gemini-3-pro");
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "x-kin-provider-result",
        HeaderValue::from_static(
            r#"{"conversation_id":"conv_hdr_1","awaiting_tool_results":true,"local_tool_drain":true}"#,
        ),
    );
    dec_hdr.observe_response_headers(&hdrs);
    assert_eq!(
        dec_hdr.provider_result_meta().conversation_id.as_deref(),
        Some("conv_hdr_1")
    );
    assert!(dec_hdr.provider_result_meta().awaiting_tool_results);
    assert!(dec_hdr.provider_result_meta().local_tool_drain);
    assert!(
        dec_hdr
            .provider_result_meta()
            .provider_model_version
            .is_none()
    );

    // 2. `event: kin_provider_result` + tool call + native `modelVersion`
    let mut dec_sse =
        GeminiUpstreamEventDecoder::new(Some(CompactString::const_new("acct-1")), "gemini-3-pro");
    let mut events = Vec::new();
    dec_sse
        .decode_chunk(
            None,
            r#"{"response":{"modelVersion":"gemini-3-pro-preview","candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_raw_1","name":"read_file","args":{"path":"a.rs"}}}]},"finishReason":"STOP"}]},"craggeminiMeta":{"conversation_id":"conv_meta_2","awaiting_tool_results":true}}"#,
            &mut events,
        )
        .unwrap();
    dec_sse
        .decode_chunk(
            Some("kin_provider_result"),
            r#"{"conversation_id":"conv_sse_3","awaiting_tool_results":true,"local_tool_drain":true,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0}}"#,
            &mut events,
        )
        .unwrap();
    dec_sse.finish(&mut events).unwrap();

    let meta = dec_sse.provider_result_meta();
    assert_eq!(meta.conversation_id.as_deref(), Some("conv_sse_3"));
    assert!(meta.awaiting_tool_results);
    assert!(meta.local_tool_drain);
    assert_eq!(
        meta.provider_model_version.as_deref(),
        Some("gemini-3-pro-preview")
    );
    assert_eq!(dec_sse.observed_tool_calls().len(), 1);
    assert_eq!(dec_sse.observed_tool_calls()[0].call_id, "call_raw_1");
    assert_eq!(
        dec_sse.observed_tool_calls()[0].raw_call_id.as_deref(),
        Some("call_raw_1")
    );
    assert_eq!(dec_sse.observed_tool_calls()[0].name, "read_file");
}

#[test]
fn gemini_switch_reset_strips_foreign_and_unknown_thoughts_emits_reset_header_and_tracks_new_owner()
{
    let foreign_sig = "sig_gem_foreign_acct_a_111122223333";
    let unknown_sig = "sig_gem_unknown_owner_444455556666";
    let acct_b_sig = "sig_gem_verified_acct_b_777788889999";

    // 1. Switch turn on acct-b (`slot_switched = true`, `session_purified = true`, `reset_generation = 2`)
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-3-pro",
        true,
    ));
    req.facts.session_key = Some("sess_gem_switch_1".to_owned());
    req.items.push(FlatItem::user_text(0, "Turn 1"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("thought from acct-a".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some(CompactString::const_new("acct-a")),
                foreign_sig,
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("thought with unknown owner".to_owned()),
            signature: Some(VendorSignature::new(VendorProto::Gemini, None, unknown_sig)),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call_1".to_owned(),
            name: "read_file".to_owned(),
            args_json: r#"{"path":"a.rs"}"#.to_owned(),
            signature: Some(VendorSignature::new(VendorProto::Gemini, None, unknown_sig)),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem::user_text(2, "Turn 2"));
    req.after_parse();

    let mut ctx_switch = SlotContext::new(TargetChannel::GeminiCrag, "slot-b");
    ctx_switch.account_id = CompactString::const_new("acct-b");
    ctx_switch.slot_switched = true;
    ctx_switch.session_purified = true;
    ctx_switch.needs_signature_strip = true;
    ctx_switch.reset_generation = 2;

    let out_switch = GeminiNativeBuilder::default()
        .fill(
            &AttemptDraft::from_shared(Arc::new(req.clone())),
            &ctx_switch,
        )
        .unwrap();
    assert_eq!(
        out_switch
            .headers
            .get("x-craggemini-session-reset")
            .and_then(|v| v.to_str().ok()),
        Some("1"),
        "switch turn must emit x-craggemini-session-reset: 1"
    );
    let conv_rg2 = out_switch
        .headers
        .get("x-craggemini-conversation-id")
        .and_then(|v| v.to_str().ok())
        .unwrap();
    let conv_rg0 =
        derive_scoped_gemini_conversation_id(None, None, None, "acct-b", "sess_gem_switch_1");
    assert_ne!(
        conv_rg2, conv_rg0,
        "reset_generation > 0 must derive a distinct CRAGGemini conversation_id"
    );
    let switch_json = serde_json::to_string(&out_switch.payload).unwrap();
    assert!(
        !switch_json.contains("\"thought\":true"),
        "switch turn must drop foreign/unverified thought:true parts: {switch_json}"
    );
    assert!(
        !switch_json.contains(foreign_sig) && !switch_json.contains(unknown_sig),
        "switch turn must strip foreign and unknown thoughtSignature: {switch_json}"
    );

    // 2. Decode upstream response from acct-b carrying `acct_b_sig` -> records owner = acct-b
    let mut dec =
        GeminiUpstreamEventDecoder::new(Some(CompactString::const_new("acct-b")), "gemini-3-pro");
    let mut evs = Vec::new();
    dec.decode_chunk(
        None,
        &format!(
            r#"{{"candidates":[{{"content":{{"role":"model","parts":[{{"text":"acct-b thinking","thought":true,"thoughtSignature":"{acct_b_sig}"}},{{"text":"done"}}]}},"finishReason":"STOP"}}]}}"#
        ),
        &mut evs,
    )
    .unwrap();
    dec.finish(&mut evs).unwrap();
    assert_eq!(
        gateway_proto::wire::gemini::lookup_gemini_signature_owner(acct_b_sig).as_deref(),
        Some("acct-b")
    );

    // 3. Turn N+1 (`slot_switched = false`, `session_purified = true`) still on acct-b:
    //    Residual unknown/foreign thoughts STILL dropped, acct-b's own verified thought KEPT,
    //    and `x-craggemini-session-reset` NOT re-emitted.
    let mut req_t3 = req;
    req_t3.items.push(FlatItem {
        turn_index: 3,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("acct-b thinking".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                gateway_proto::wire::gemini::lookup_gemini_signature_owner(acct_b_sig),
                acct_b_sig,
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req_t3.items.push(FlatItem::user_text(4, "Turn 3"));
    req_t3.after_parse();

    let mut ctx_t3 = ctx_switch.clone();
    ctx_t3.slot_switched = false;
    ctx_t3.session_purified = true;
    ctx_t3.needs_signature_strip = true;
    let out_t3 = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req_t3)), &ctx_t3)
        .unwrap();
    assert!(
        out_t3.headers.get("x-craggemini-session-reset").is_none(),
        "post-switch same-account Turn N+1 must not re-emit x-craggemini-session-reset"
    );
    let t3_json = serde_json::to_string(&out_t3.payload).unwrap();
    assert!(
        !t3_json.contains(foreign_sig) && !t3_json.contains(unknown_sig),
        "Turn N+1 must still strip residual foreign/unknown signatures: {t3_json}"
    );
    assert!(
        !t3_json.contains("thought with unknown owner"),
        "Turn N+1 must still drop residual unverified thought block: {t3_json}"
    );
    assert!(
        t3_json.contains(acct_b_sig),
        "Turn N+1 must preserve acct-b's own verified thoughtSignature: {t3_json}"
    );
}

#[test]
fn decoder_generates_unique_opaque_response_id_never_static_msg_gemini() {
    let frame = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut dec = GeminiUpstreamEventDecoder::new(None, "gemini-2.5-pro".to_owned());
        let mut events = Vec::new();
        dec.decode_chunk(None, frame, &mut events).unwrap();
        dec.finish(&mut events).unwrap();
        let msg_id = events
            .iter()
            .find_map(|ev| match ev {
                FlatStreamEvent::MessageStart { message_id, .. } => Some(message_id.clone()),
                _ => None,
            })
            .expect("MessageStart emitted");
        assert_ne!(msg_id, "msg_gemini");
        assert_eq!(msg_id.len(), 22);
        assert!(
            msg_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "opaque base64url responseId expected, got `{msg_id}`"
        );
        ids.push(msg_id);
    }
    assert_ne!(ids[0], ids[1]);

    // When `craggeminiMeta.response_id` is present and chunk omits `responseId`, prefer it.
    let meta_frame = "data: {\"craggeminiMeta\":{\"response_id\":\"resp_from_upstream_123\"},\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let mut dec_meta = GeminiUpstreamEventDecoder::new(None, "gemini-2.5-pro".to_owned());
    let mut meta_events = Vec::new();
    dec_meta
        .decode_chunk(None, meta_frame, &mut meta_events)
        .unwrap();
    dec_meta.finish(&mut meta_events).unwrap();
    let meta_id = meta_events
        .iter()
        .find_map(|ev| match ev {
            FlatStreamEvent::MessageStart { message_id, .. } => Some(message_id.clone()),
            _ => None,
        })
        .expect("MessageStart emitted");
    assert_eq!(meta_id, "resp_from_upstream_123");
}

#[test]
fn agycli_turn2_function_response_uses_user_role_and_strips_collision_prefix() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "Read main.rs"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call_abc123".to_owned(),
            name: "read_file".to_owned(),
            args_json: r#"{"path":"main.rs"}"#.to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "call_abc123".to_owned(),
            tool_name: Some("read_file".to_owned()),
            output_text: "fn main() {}".to_owned(),
            attachments: Vec::new(),
            is_error: false,
            loaded_tools: Vec::new(),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    assert_eq!(out.payload.contents.len(), 3);
    assert_eq!(out.payload.contents[2]["role"], "user");
    assert_eq!(
        out.payload.contents[2]["parts"][0]["functionResponse"]["name"],
        "read_file"
    );
    assert_eq!(
        out.payload.contents[2]["parts"][0]["functionResponse"]["id"],
        "call_abc123"
    );
    assert_eq!(
        restore_inbound_gemini_tool_name("mcp_crag_a1b2c3d4_read_file", None),
        "read_file"
    );
}

#[test]
fn c3_gemini_native_builder_normalizes_snake_case_generation_config_cleanly() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-4-neon",
        true,
    ));
    req.params.max_tokens = Some(512);
    req.params.temperature = Some(0.2);
    req.params.top_p = Some(0.9);
    req.params.thinking = ThinkingMode::Level {
        level: CompactString::const_new("high"),
    };
    req.passthrough.gemini_generation_config = Some(json!({
        "max_output_tokens": 512,
        "temperature": 0.2,
        "top_p": 0.9,
        "response_mime_type": "application/json",
        "response_schema": {"type": "object", "properties": {"ok": {"type": "boolean"}}},
        "thinking_config": {
            "include_thoughts": true,
            "thinking_level": "HIGH"
        }
    }));
    req.items
        .push(FlatItem::user_text(0, "Return JSON {ok: true}."));
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-c3");
    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    let gc = out
        .payload
        .generation_config
        .expect("expected generationConfig")
        .as_object()
        .cloned()
        .unwrap();
    assert_eq!(gc.get("maxOutputTokens"), Some(&json!(512)));
    assert_eq!(gc.get("topP"), Some(&json!(0.9)));
    assert_eq!(gc.get("responseMimeType"), Some(&json!("application/json")));
    assert!(gc.contains_key("responseSchema"));
    assert!(gc.contains_key("thinkingConfig"));
    for snake in [
        "max_output_tokens",
        "top_p",
        "response_mime_type",
        "response_schema",
        "thinking_config",
    ] {
        assert!(
            !gc.contains_key(snake),
            "outbound generationConfig leaked snake_case key `{snake}`: {gc:?}"
        );
    }
    let tc = gc["thinkingConfig"].as_object().unwrap();
    assert!(!tc.contains_key("include_thoughts"));
    assert!(!tc.contains_key("thinking_level"));
}

#[test]
fn gemini_image_response_modalities_and_multi_candidate_inline_data_roundtrip() {
    // 1. Outbound builder forwards `responseModalities: ["IMAGE"]` & `imageConfig`,
    //    and strips `thinkingConfig` for `nano-banana-pro-preview` / `gemini-3.1-flash-image`.
    for model in ["gemini-3.1-flash-image", "nano-banana-pro-preview"] {
        let mut req =
            NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Gemini, model, true));
        req.params.thinking = ThinkingMode::Level {
            level: CompactString::const_new("high"),
        };
        req.passthrough.gemini_generation_config = Some(json!({
            "response_modalities": ["IMAGE"],
            "image_config": { "aspect_ratio": "4:3" },
            "candidate_count": 2
        }));
        req.items.push(FlatItem::user_text(0, "draw a pine tree"));
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-img");
        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let gc = out
            .payload
            .generation_config
            .expect("expected generationConfig");
        assert_eq!(gc["responseModalities"], json!(["IMAGE"]));
        assert_eq!(gc["imageConfig"], json!({ "aspectRatio": "4:3" }));
        assert_eq!(gc["candidateCount"], json!(2));
        assert!(
            gc.get("thinkingConfig").is_none(),
            "image model `{model}` must not emit thinkingConfig: {gc}"
        );
    }

    // 2. Upstream decoder preserves both `inlineData` and `inline_data` across candidates
    //    for BOTH streaming (`GeminiStreamEncoder`) and non-streaming (`GeminiResponseRenderer`).
    let mut dec = GeminiUpstreamEventDecoder::new(
        Some(CompactString::const_new("acct-img")),
        "gemini-3.1-flash-image",
    );
    let mut events = Vec::new();
    let sse_frame = json!({
        "responseId": "resp_img_1527",
        "modelVersion": "gemini-3.1-flash-image",
        "candidates": [
            {
                "index": 0,
                "content": {
                    "role": "model",
                    "parts": [
                        { "inlineData": { "mimeType": "image/png", "data": "iVBORw0KGgo=" } }
                    ]
                },
                "finishReason": "STOP"
            },
            {
                "index": 1,
                "content": {
                    "role": "model",
                    "parts": [
                        { "inline_data": { "mime_type": "image/webp", "data": "UklGRg==" } }
                    ]
                }
            }
        ]
    })
    .to_string();
    dec.decode_chunk(None, &sse_frame, &mut events).unwrap();
    dec.finish(&mut events).unwrap();

    // Streaming check
    let mut stream_enc = gateway_proto::wire::gemini::GeminiStreamEncoder::sse();
    let mut sse_out = bytes::BytesMut::new();
    for ev in &events {
        gateway_proto::wire::ClientStreamEncoder::encode(&mut stream_enc, ev.clone(), &mut sse_out)
            .unwrap();
    }
    gateway_proto::wire::ClientStreamEncoder::finish(&mut stream_enc, &mut sse_out).unwrap();
    let sse_text = std::str::from_utf8(&sse_out).unwrap();
    assert!(sse_text.contains(r#""mimeType":"image/png""#), "{sse_text}");
    assert!(sse_text.contains(r#""data":"iVBORw0KGgo=""#), "{sse_text}");
    assert!(
        sse_text.contains(r#""mimeType":"image/webp""#),
        "{sse_text}"
    );
    assert!(sse_text.contains(r#""data":"UklGRg==""#), "{sse_text}");
    assert!(sse_text.contains(r#""finishReason":"STOP""#), "{sse_text}");

    // Non-streaming check
    let mut collector = FlatResultCollector::new();
    collector.extend_events(events);
    let collected = collector.finish().unwrap();
    let rendered = gateway_proto::wire::ClientResponseRenderer::render(
        &gateway_proto::wire::gemini::GeminiResponseRenderer,
        &collected,
    )
    .unwrap();
    let json_resp: Value = serde_json::from_slice(&rendered.body).unwrap();
    let parts = json_resp["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 2, "{json_resp}");
    assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
    assert_eq!(parts[0]["inlineData"]["data"], "iVBORw0KGgo=");
    assert_eq!(parts[1]["inlineData"]["mimeType"], "image/webp");
    assert_eq!(parts[1]["inlineData"]["data"], "UklGRg==");
}

#[test]
fn default_google_search_config_reader_and_craggemini_injection_boundaries() {
    assert!(resolve_gemini_default_google_search(&json!({})));
    assert!(!resolve_gemini_default_google_search(&json!({
        "gemini": { "default_google_search": false }
    })));
    assert!(resolve_gemini_default_google_search(&json!({
        "gemini": { "default_google_search": true }
    })));
    assert!(!resolve_gemini_default_google_search(&json!({
        "routing": { "gemini": { "default_google_search": false } }
    })));

    let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-search");
    let direct_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Gemini),
        "slot-direct",
    );

    // 1. Plain chat across all 4 inbound protocols injects `{"googleSearch": {}}` on CRAGGemini
    //    when enabled, and does NOT inject when disabled or on non-CRAG channels.
    for proto in [
        WireProtocol::Gemini,
        WireProtocol::Anthropic,
        WireProtocol::OpenAiChat,
        WireProtocol::OpenAiResponses,
    ] {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(proto, "gemini-4-neon", true));
        req.items
            .push(FlatItem::user_text(0, "What happened today?"));
        req.after_parse();
        let draft = AttemptDraft::from_shared(Arc::new(req));

        let off = GeminiNativeBuilder::default()
            .fill(&draft, &crag_ctx)
            .unwrap();
        assert!(
            off.payload.tools.is_none(),
            "disabled must not inject for {proto:?}"
        );

        let on = GeminiNativeBuilder::default()
            .with_default_google_search(true)
            .fill(&draft, &crag_ctx)
            .unwrap();
        assert_eq!(on.payload.tools, Some(vec![json!({ "googleSearch": {} })]));
        assert!(on.payload.tool_config.is_none());

        let direct = GeminiNativeBuilder::default()
            .with_default_google_search(true)
            .fill(&draft, &direct_ctx)
            .unwrap();
        assert!(
            direct.payload.tools.is_none(),
            "non-CRAG channel must not auto-inject googleSearch"
        );
    }

    // 2. Coexists with client functionDeclarations when tool_choice is Auto, and deduplicates
    //    when caller already passed googleSearch.
    let mut with_tools = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "gemini-4-neon",
        true,
    ));
    with_tools.tools.push(FlatToolDef::function(
        "read_file",
        Some("Read a file".to_owned()),
        json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    ));
    with_tools
        .items
        .push(FlatItem::user_text(0, "Read Cargo.toml"));
    with_tools.after_parse();
    let draft_tools = AttemptDraft::from_shared(Arc::new(with_tools.clone()));
    let out_tools = GeminiNativeBuilder::default()
        .with_default_google_search(true)
        .fill(&draft_tools, &crag_ctx)
        .unwrap();
    let tools_arr = out_tools.payload.tools.expect("expected tools");
    assert_eq!(tools_arr.len(), 2);
    assert!(tools_arr[0].get("functionDeclarations").is_some());
    assert_eq!(tools_arr[1], json!({ "googleSearch": {} }));

    let mut dup_req = with_tools.clone();
    dup_req
        .passthrough
        .gemini_google_tools
        .push(json!({ "googleSearch": {} }));
    dup_req.after_parse();
    let draft_dup = AttemptDraft::from_shared(Arc::new(dup_req));
    let out_dup = GeminiNativeBuilder::default()
        .with_default_google_search(true)
        .fill(&draft_dup, &crag_ctx)
        .unwrap();
    let dup_arr = out_dup.payload.tools.expect("expected tools");
    assert_eq!(
        dup_arr
            .iter()
            .filter(|t| t.get("googleSearch").is_some())
            .count(),
        1,
        "must not duplicate googleSearch when already present"
    );

    // 3. Skips on ToolChoice::None, ToolChoice::Tool (specific forced tool), and compact turns.
    let mut none_req = with_tools.clone();
    none_req.tool_choice = ToolChoice::None;
    none_req.after_parse();
    let out_none = GeminiNativeBuilder::default()
        .with_default_google_search(true)
        .fill(&AttemptDraft::from_shared(Arc::new(none_req)), &crag_ctx)
        .unwrap();
    assert!(out_none.payload.tools.is_none());

    let mut forced_req = with_tools.clone();
    forced_req.tool_choice = ToolChoice::Tool {
        name: "read_file".to_owned(),
    };
    forced_req.after_parse();
    let out_forced = GeminiNativeBuilder::default()
        .with_default_google_search(true)
        .fill(&AttemptDraft::from_shared(Arc::new(forced_req)), &crag_ctx)
        .unwrap();
    let forced_arr = out_forced
        .payload
        .tools
        .expect("expected functionDeclarations");
    assert_eq!(forced_arr.len(), 1);
    assert!(forced_arr[0].get("functionDeclarations").is_some());

    let mut compact_req = with_tools;
    compact_req
        .passthrough
        .extra_fields
        .insert("is_compact".to_owned(), json!(true));
    compact_req.after_parse();
    let out_compact = GeminiNativeBuilder::default()
        .with_default_google_search(true)
        .fill(&AttemptDraft::from_shared(Arc::new(compact_req)), &crag_ctx)
        .unwrap();
    assert!(out_compact.payload.tools.is_none());
}

#[test]
fn normalize_gemini_model_strips_anti_claude_prefix_and_keeps_ag_gpt() {
    assert_eq!(
        normalize_gemini_model_and_effort("models/anti-claude-sonnet-4-6(high)"),
        ("claude-sonnet-4-6".to_owned(), Some("high".to_owned()))
    );
    assert_eq!(
        normalize_gemini_model_and_effort("anti-claude-opus-4-6[1m]"),
        ("claude-opus-4-6".to_owned(), None)
    );
    assert_eq!(
        normalize_gemini_model_and_effort("ag-gpt-oss-120b-medium"),
        ("ag-gpt-oss-120b-medium".to_owned(), None)
    );
}

#[test]
fn builder_falls_back_to_semantic_auto_on_missing_or_invalid_thinking_across_4_inbound_protocols() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;
    use gateway_proto::wire::gemini::GeminiWireParser;
    use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let headers = HeaderMap::new();
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");

    // 1) Missing thinking config across all 4 real inbound wire parsers on Gen 3/4 and Gen 2.5
    let bare_cases: Vec<(&str, NormalizedFlatRequest)> = vec![
        (
            "gemini-gen4",
            GeminiWireParser::new(Some("gemini-4-neon".to_owned()), false)
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "openai-chat-gen3",
            OpenAiChatWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-3-pro",
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "openai-responses-gen4",
            OpenAiResponsesWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-carbon",
                        "input": "hi"
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "anthropic-gen3",
            AnthropicWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-3.8-flash",
                        "max_tokens": 128,
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
    ];
    for (label, req) in bare_cases {
        let out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        let tc = &out.payload.generation_config.as_ref().unwrap()["thinkingConfig"];
        assert_eq!(
            tc,
            &json!({ "thinkingLevel": "medium", "includeThoughts": true }),
            "{label} missing thinking must default to semantic auto (medium)"
        );
    }

    // Gen 2.5 missing thinking -> thinkingBudget: 8192
    let bare_25 = OpenAiChatWireParser
        .parse_normalized(
            &serde_json::to_vec(&json!({
                "model": "gemini-2.5-pro",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
            &headers,
        )
        .unwrap();
    let out_25 = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(bare_25)), &ctx)
        .unwrap();
    assert_eq!(
        out_25.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
        json!({ "thinkingBudget": 8192, "includeThoughts": true })
    );

    // 2) Invalid thinking parameters across all 4 inbound wire parsers + invalid paren suffix
    let invalid_cases: Vec<(&str, NormalizedFlatRequest)> = vec![
        (
            "gemini-invalid-level",
            GeminiWireParser::new(Some("gemini-4-neon".to_owned()), false)
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                        "generationConfig": { "thinkingConfig": { "thinkingLevel": "bogus" } }
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "gemini-non-object-tc",
            GeminiWireParser::new(Some("gemini-3-pro".to_owned()), false)
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                        "generationConfig": { "thinking_config": "bad" }
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "openai-chat-invalid-effort",
            OpenAiChatWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-neon(bogus)",
                        "reasoning_effort": "turbo",
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "openai-responses-invalid-effort",
            OpenAiResponsesWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-3-pro",
                        "reasoning": { "effort": "not_a_level" },
                        "input": "hi"
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "anthropic-invalid-thinking-and-effort",
            AnthropicWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-argon",
                        "max_tokens": 128,
                        "thinking": { "type": "unknown_mode" },
                        "output_config": { "effort": "invalid_tier" },
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
    ];
    for (label, req) in invalid_cases {
        let out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        assert!(
            !out.payload.model.as_deref().unwrap_or("").contains('('),
            "{label} must strip invalid parenthesized effort from model: {:?}",
            out.payload.model
        );
        let gc = out.payload.generation_config.as_ref().unwrap();
        assert!(
            gc.get("thinking_config").is_none(),
            "{label} must strip snake_case thinking_config"
        );
        assert_eq!(
            gc["thinkingConfig"],
            json!({ "thinkingLevel": "medium", "includeThoughts": true }),
            "{label} invalid thinking must fall back to semantic auto (medium)"
        );
    }

    // 3) Explicit disable preserved across protocols (including `off`/`disabled`)
    for (label, req) in [
        (
            "gemini-off",
            GeminiWireParser::new(Some("gemini-4-neon".to_owned()), false)
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                        "generationConfig": { "thinkingConfig": { "thinkingLevel": "off" } }
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "responses-disabled",
            OpenAiResponsesWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-neon",
                        "reasoning": { "effort": "disabled" },
                        "input": "hi"
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "chat-none",
            OpenAiChatWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-neon",
                        "reasoning_effort": "none",
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
    ] {
        let out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        assert_eq!(
            out.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
            json!({ "thinkingLevel": "low", "includeThoughts": false }),
            "{label} explicit disable must remain disabled"
        );
    }

    // 4) Non-thinking Google models must not get thinkingConfig injected
    let img_req = OpenAiChatWireParser
        .parse_normalized(
            &serde_json::to_vec(&json!({
                "model": "gemini-2.0-flash",
                "reasoning_effort": "bogus",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
            &headers,
        )
        .unwrap();
    let img_out = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(img_req)), &ctx)
        .unwrap();
    assert!(
        img_out
            .payload
            .generation_config
            .as_ref()
            .and_then(|g| g.get("thinkingConfig"))
            .is_none(),
        "non-thinking model must omit thinkingConfig"
    );
}

#[test]
fn gemini_crag_forwards_structured_outputs_across_all_protocols() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;
    use gateway_proto::wire::gemini::GeminiWireParser;
    use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let headers = HeaderMap::new();
    let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-crag-schema");
    let direct_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Gemini),
        "slot-direct-schema",
    );

    // 1. Exact customer Gemini request with `responseMimeType` + OpenAPI uppercase `responseSchema`
    let gemini_req_bytes = serde_json::to_vec(&json!({
        "contents": [
            {
                "role": "user",
                "parts": [{ "text": "给出 3 个常见 HTTP 状态码（200、429、503）的简短中文含义和是否应重试。" }]
            }
        ],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseSchema": {
                "type": "OBJECT",
                "properties": {
                    "items": {
                        "type": "ARRAY",
                        "items": {
                            "type": "OBJECT",
                            "properties": {
                                "code": { "type": "INTEGER" },
                                "meaning": { "type": "STRING" },
                                "retryable": { "type": "BOOLEAN" }
                            },
                            "required": ["code", "meaning", "retryable"]
                        }
                    }
                },
                "required": ["items"]
            },
            "thinkingConfig": {
                "includeThoughts": true,
                "thinkingLevel": "HIGH"
            }
        }
    }))
    .unwrap();
    let mut gem_req = GeminiWireParser::default()
        .parse_normalized(&gemini_req_bytes, &headers)
        .unwrap();
    gem_req.facts.requested_model = "gemini-4-neon".to_owned();
    gem_req.after_parse();
    let gem_draft = AttemptDraft::from_shared(Arc::new(gem_req));

    let crag_out = GeminiNativeBuilder::default()
        .fill(&gem_draft, &crag_ctx)
        .unwrap();
    let crag_body = &crag_out.transport_envelope.as_ref().unwrap()["body"];
    let rf = &crag_body["response_format"];
    assert_eq!(rf["type"], "json_schema");
    assert_eq!(rf["json_schema"]["schema"]["type"], "object");
    assert_eq!(
        rf["json_schema"]["schema"]["properties"]["items"]["type"],
        "array"
    );
    assert_eq!(
        rf["json_schema"]["schema"]["properties"]["items"]["items"]["properties"]["code"]["type"],
        "integer"
    );
    assert_eq!(
        crag_body["generationConfig"]["thinkingConfig"],
        json!({ "thinkingLevel": "high", "includeThoughts": true })
    );

    // Direct Gemini API must NOT emit non-Gemini top-level `response_format`
    let direct_out = GeminiNativeBuilder::default()
        .fill(&gem_draft, &direct_ctx)
        .unwrap();
    assert!(direct_out.payload.response_format.is_none());
    assert_eq!(
        direct_out.payload.generation_config.as_ref().unwrap()["responseMimeType"],
        "application/json"
    );

    // 2. OpenAI Chat, OpenAI Responses, and Anthropic structured outputs -> GeminiCrag & GeminiDirect
    let cross_cases = [
        (
            "openai-chat-schema",
            OpenAiChatWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-neon",
                        "messages": [{"role": "user", "content": "hi"}],
                        "response_format": {
                            "type": "json_schema",
                            "json_schema": {
                                "name": "status_list",
                                "description": "HTTP codes",
                                "schema": {
                                    "type": "object",
                                    "properties": { "code": { "type": "integer" } },
                                    "required": ["code"]
                                }
                            }
                        }
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "openai-responses-schema",
            OpenAiResponsesWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-neon",
                        "input": "hi",
                        "text": {
                            "format": {
                                "type": "json_schema",
                                "name": "status_list",
                                "schema": {
                                    "type": "object",
                                    "properties": { "code": { "type": "integer" } },
                                    "required": ["code"]
                                }
                            }
                        }
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
        (
            "anthropic-output-config",
            AnthropicWireParser
                .parse_normalized(
                    &serde_json::to_vec(&json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 256,
                        "messages": [{"role": "user", "content": "hi"}],
                        "output_config": {
                            "format": {
                                "type": "json_schema",
                                "schema": {
                                    "type": "object",
                                    "properties": { "code": { "type": "integer" } },
                                    "required": ["code"]
                                }
                            }
                        }
                    }))
                    .unwrap(),
                    &headers,
                )
                .unwrap(),
        ),
    ];
    for (label, req) in cross_cases {
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let c_out = GeminiNativeBuilder::default()
            .fill(&draft, &crag_ctx)
            .unwrap();
        let c_rf = &c_out.transport_envelope.as_ref().unwrap()["body"]["response_format"];
        assert_eq!(
            c_rf["type"], "json_schema",
            "{label} must emit top-level response_format on GeminiCrag"
        );
        assert_eq!(
            c_rf["json_schema"]["schema"]["properties"]["code"]["type"], "integer",
            "{label} must preserve schema on GeminiCrag"
        );

        let d_out = GeminiNativeBuilder::default()
            .fill(&draft, &direct_ctx)
            .unwrap();
        assert!(
            d_out.payload.response_format.is_none(),
            "{label} must not emit top-level response_format on GeminiDirect"
        );
        let d_gc = d_out.payload.generation_config.as_ref().unwrap();
        assert_eq!(d_gc["responseMimeType"], "application/json", "{label}");
        assert_eq!(
            d_gc["responseJsonSchema"]["properties"]["code"]["type"], "integer",
            "{label}"
        );
    }

    // 3. Gemini `text/x.enum` -> injected into systemInstruction and stripped from generationConfig on CRAG
    let enum_bytes = serde_json::to_vec(&json!({
        "contents": [{"role": "user", "parts": [{"text": "classify"}]}],
        "generationConfig": {
            "responseMimeType": "text/x.enum",
            "responseSchema": { "type": "STRING", "enum": ["OK", "RETRY", "FAIL"] }
        }
    }))
    .unwrap();
    let mut enum_req = GeminiWireParser::default()
        .parse_normalized(&enum_bytes, &headers)
        .unwrap();
    enum_req.facts.requested_model = "gemini-4-neon".to_owned();
    enum_req.after_parse();
    let enum_out = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(enum_req)), &crag_ctx)
        .unwrap();
    let enum_body = &enum_out.transport_envelope.as_ref().unwrap()["body"];
    assert!(enum_body.get("response_format").is_none());
    let sys_text = enum_body["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap();
    assert!(sys_text.contains("OK\nRETRY\nFAIL"));
    assert!(
        enum_body["generationConfig"]
            .get("responseMimeType")
            .is_none(),
        "enum responseMimeType must be stripped on CRAG to avoid duplicate injection"
    );
}

#[test]
fn kin_provider_result_usage_does_not_double_count_thoughts_or_cached_input() {
    use bytes::BytesMut;
    use gateway_proto::wire::ClientStreamEncoder;
    use gateway_proto::wire::gemini::GeminiStreamEncoder;

    // 1. Exact customer Case A: usageMetadata (4646 / 34 / 226) + kin_provider_result
    //    (input_tokens=4646 uncached, output_tokens=260 total incl. 226 thoughts).
    let mut dec_a = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut events_a = Vec::new();
    dec_a
        .decode_chunk(
            None,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"thinking...","thought":true},{"text":"{\"items\":[]}"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4646,"cachedContentTokenCount":0,"candidatesTokenCount":34,"thoughtsTokenCount":226,"totalTokenCount":4906}}"#,
            &mut events_a,
        )
        .unwrap();
    dec_a
        .decode_chunk(
            Some("kin_provider_result"),
            r#"{"conversation_id":"cs_a1","usage":{"input_tokens":4646,"output_tokens":260,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"thinking_tokens":226}}"#,
            &mut events_a,
        )
        .unwrap();
    dec_a.finish(&mut events_a).unwrap();

    let last_usage_a = events_a
        .iter()
        .rev()
        .find_map(|ev| match ev {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected Usage event");
    assert_eq!(last_usage_a.input_tokens, Some(4646));
    assert_eq!(
        last_usage_a.output_tokens,
        Some(260),
        "output_tokens must remain 260 (34 visible + 226 thoughts), NOT 486"
    );
    assert_eq!(last_usage_a.reasoning_tokens, Some(226));

    // Verify downstream Gemini JSON `usageMetadata` matches native Google accounting!
    let mut enc_a = GeminiStreamEncoder::new(true);
    let mut sse_a = BytesMut::new();
    for ev in &events_a {
        enc_a.encode(ev.clone(), &mut sse_a).unwrap();
    }
    enc_a.finish(&mut sse_a).unwrap();
    let sse_text_a = std::str::from_utf8(&sse_a).unwrap();
    let last_usage_meta_a: Value = sse_text_a
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter_map(|v| v.get("usageMetadata").cloned())
        .next_back()
        .expect("expected encoded Gemini usageMetadata");
    assert_eq!(last_usage_meta_a["promptTokenCount"], 4646);
    assert_eq!(
        last_usage_meta_a["candidatesTokenCount"], 34,
        "candidatesTokenCount must exclude thoughtsTokenCount (34, NOT 260)"
    );
    assert_eq!(last_usage_meta_a["thoughtsTokenCount"], 226);
    assert_eq!(
        last_usage_meta_a["totalTokenCount"], 4906,
        "totalTokenCount must be 4646 + 34 + 226 = 4906, NOT 5132"
    );

    // 2. Exact customer Case B: 4921 prompt, 30 visible, 92 thoughts -> total 5043 (NOT 5135)
    let mut dec_b = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut events_b = Vec::new();
    dec_b
        .decode_chunk(
            None,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"总 QPS：547"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4921,"candidatesTokenCount":30,"thoughtsTokenCount":92,"totalTokenCount":5043}}"#,
            &mut events_b,
        )
        .unwrap();
    dec_b
        .decode_chunk(
            Some("kin_provider_result"),
            r#"{"conversation_id":"cs_b1","usage":{"input_tokens":4921,"output_tokens":122,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"thinking_tokens":92}}"#,
            &mut events_b,
        )
        .unwrap();
    dec_b.finish(&mut events_b).unwrap();
    let last_usage_b = events_b
        .iter()
        .rev()
        .find_map(|ev| match ev {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .unwrap();
    assert_eq!(last_usage_b.input_tokens, Some(4921));
    assert_eq!(last_usage_b.output_tokens, Some(122));
    assert_eq!(last_usage_b.reasoning_tokens, Some(92));

    // 3. Standalone `kin_provider_result` with cached input: `input_tokens` is ALREADY uncached,
    //    so `cache_read_input_tokens` must NOT be subtracted a second time.
    let mut dec_c = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut events_c = Vec::new();
    dec_c
        .decode_chunk(
            Some("kin_provider_result"),
            r#"{"conversation_id":"cs_c1","usage":{"input_tokens":1646,"output_tokens":260,"cache_read_input_tokens":3000,"cache_creation_input_tokens":0,"thinking_tokens":226}}"#,
            &mut events_c,
        )
        .unwrap();
    let last_usage_c = events_c
        .iter()
        .rev()
        .find_map(|ev| match ev {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        last_usage_c.input_tokens,
        Some(1646),
        "uncached input_tokens must remain 1646, NOT saturate to 0"
    );
    assert_eq!(last_usage_c.cache_read_input_tokens, Some(3000));
    assert_eq!(last_usage_c.output_tokens, Some(260));
    assert_eq!(last_usage_c.reasoning_tokens, Some(226));

    // 4. Sparse `kin_provider_result` omitting `thinking_tokens` + trailing all-zero `local_tool_drain`
    let mut dec_d = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut events_d = Vec::new();
    dec_d
        .decode_chunk(
            None,
            r#"{"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":400,"candidatesTokenCount":34,"thoughtsTokenCount":226,"totalTokenCount":1260}}"#,
            &mut events_d,
        )
        .unwrap();
    dec_d
        .decode_chunk(
            Some("kin_provider_result"),
            r#"{"conversation_id":"cs_d1","usage":{"input_tokens":600,"output_tokens":260,"cache_read_input_tokens":400}}"#,
            &mut events_d,
        )
        .unwrap();
    dec_d
        .decode_chunk(
            Some("kin_provider_result"),
            r#"{"conversation_id":"cs_d1","local_tool_drain":true,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0}}"#,
            &mut events_d,
        )
        .unwrap();
    let last_usage_d = events_d
        .iter()
        .rev()
        .find_map(|ev| match ev {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .unwrap();
    assert_eq!(last_usage_d.input_tokens, Some(600));
    assert_eq!(last_usage_d.cache_read_input_tokens, Some(400));
    assert_eq!(last_usage_d.output_tokens, Some(260));
    assert_eq!(last_usage_d.reasoning_tokens, Some(226));
}

#[test]
fn compact_builder_strips_thinking_media_and_thinking_config_and_trims_oversized_acp_payload_utf8()
{
    let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-3.1-pro",
        true,
    ));
    flat.directives.push(SystemDirective::custom_leading(
        "You are a helpful AI assistant tasked with summarizing conversations.".to_owned(),
    ));
    flat.items.push(FlatItem::user_text(
        0,
        "目标：修复认证与重试模块 🚀".to_owned(),
    ));
    flat.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("long internal thought that should be stripped".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                None,
                "sig_should_strip",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    flat.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Image,
            media_type: CompactString::const_new("image/png"),
            source: MediaSource::Base64 {
                data: "iVBORw0KGgoAAAANSUhEUg==".to_owned(),
            },
            detail: None,
            filename: None,
            context: None,
            citations: None,
            video_metadata: None,
            media_resolution: None,
            media_options: None,
        }),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    flat.items.push(FlatItem::user_text(
        3,
        format!(
            "中段超长历史：{}\nProvide a detailed but concise summary of our conversation above.",
            "中文日志🔥".repeat(18_000)
        ),
    ));
    flat.passthrough
        .extra_fields
        .insert("is_compact".to_owned(), json!(true));
    flat.passthrough
        .extra_fields
        .insert("prompt_overflow_policy".to_owned(), json!("reject"));
    flat.passthrough
        .extra_fields
        .insert("max_acp_prompt_text_bytes".to_owned(), json!(16_000));
    flat.after_parse();

    let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-compact");
    let out = GeminiNativeBuilder::with_max_acp_prompt_text_bytes(16_000)
        .fill(&AttemptDraft::from_shared(Arc::new(flat)), &crag_ctx)
        .expect("compact builder must trim oversized payload instead of returning InvalidDraft");

    let body_json = serde_json::to_value(&out.payload).unwrap();
    let body_str = body_json.to_string();
    assert!(
        !body_str.contains("long internal thought"),
        "historical thinking must be stripped on compact"
    );
    assert!(
        !body_str.contains("sig_should_strip"),
        "thoughtSignature must be stripped on compact"
    );
    assert!(
        !body_str.contains("inlineData"),
        "historical media must be downgraded to placeholder text on compact"
    );
    assert!(
        body_json["generationConfig"]
            .get("thinkingConfig")
            .is_none(),
        "compact must not inject default thinkingConfig: {:?}",
        body_json["generationConfig"]
    );
    assert!(
        measure_acp_prompt_text_bytes(&out.payload) <= 16_000,
        "trimmed compact payload must stay within effective ACP limit"
    );
    assert!(body_str.contains("目标：修复认证与重试模块"));
    assert!(body_str.contains("Provide a detailed but concise summary"));
}

#[test]
fn gemini_native_maps_openai_image_generation_tool_and_treats_nano_banana_3_as_non_thinking() {
    assert!(is_non_thinking_gemini_model("gemini-nano-banana-3"));
    assert!(is_non_thinking_gemini_model("nano-banana-3"));

    let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gemini-4-hydrogen",
        true,
    ));
    flat.items
        .push(FlatItem::user_text(0, "Draw a red circle".to_owned()));
    flat.tools.push(gateway_ir::FlatToolDef {
        custom_tool: false,
        name: "image_generation".to_owned(),
        description: None,
        input_schema: Value::Null,
        strict: None,
        defer_loading: false,
        eager_input_streaming: None,
        cache_ttl: None,
        cache_scope: None,
        server_tool_type: Some(CompactString::const_new("image_generation")),
        raw_server_spec: Some(json!({
            "type": "image_generation",
            "size": "1792x1024",
            "quality": "high"
        })),
        namespace: None,
        namespace_description: None,
        namespace_raw_name: None,
    });
    flat.after_parse();

    let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-img");
    let out = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(flat)), &crag_ctx)
        .expect("builder must map image_generation tool into generationConfig");
    let body = serde_json::to_value(&out.payload).unwrap();
    assert_eq!(
        body["generationConfig"]["responseModalities"],
        json!(["TEXT", "IMAGE"])
    );
    assert_eq!(
        body["generationConfig"]["imageConfig"]["aspectRatio"],
        "16:9"
    );
    assert_eq!(body["generationConfig"]["imageConfig"]["imageSize"], "4K");
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        assert!(
            !tools
                .iter()
                .any(|t| t.to_string().contains("image_generation")),
            "image_generation tool must not leak into Gemini tools[]: {tools:?}"
        );
    }
}

#[test]
fn partner_crag_models_emit_thinking_level_and_gemini4_preserves_xhigh() {
    let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-1");

    // 1. anti-claude-* with explicit effort="high" emits thinkingLevel (never thinkingBudget)
    let mut flat_high = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "anti-claude-sonnet-4-6",
        false,
    ));
    flat_high.params.thinking = ThinkingMode::Adaptive { display: None };
    flat_high.params.effort = Some(CompactString::const_new("high"));
    flat_high.items.push(FlatItem::user_text(0, "hi"));
    flat_high.after_parse();
    let out_high = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(flat_high)), &crag_ctx)
        .unwrap();
    let tc_high =
        &serde_json::to_value(&out_high.payload).unwrap()["generationConfig"]["thinkingConfig"];
    assert_eq!(tc_high["thinkingLevel"], "high");
    assert!(tc_high.get("thinkingBudget").is_none());

    // 2. anti-claude-* with thinking=disabled emits thinkingLevel="none", includeThoughts=false
    let mut flat_off = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "anti-claude-opus-4-6",
        false,
    ));
    flat_off.params.thinking = ThinkingMode::Disabled;
    flat_off.items.push(FlatItem::user_text(0, "hi"));
    flat_off.after_parse();
    let out_off = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(flat_off)), &crag_ctx)
        .unwrap();
    let tc_off =
        &serde_json::to_value(&out_off.payload).unwrap()["generationConfig"]["thinkingConfig"];
    assert_eq!(tc_off["thinkingLevel"], "none");
    assert_eq!(tc_off["includeThoughts"], false);
    assert!(tc_off.get("thinkingBudget").is_none());

    // 3. gemini-4-neon preserves xhigh instead of clamping to high
    let mut flat_g4 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gemini-4-neon",
        false,
    ));
    flat_g4.params.thinking = ThinkingMode::Level {
        level: CompactString::const_new("xhigh"),
    };
    flat_g4.items.push(FlatItem::user_text(0, "hi"));
    flat_g4.after_parse();
    let out_g4 = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(flat_g4)), &crag_ctx)
        .unwrap();
    let tc_g4 =
        &serde_json::to_value(&out_g4.payload).unwrap()["generationConfig"]["thinkingConfig"];
    assert_eq!(tc_g4["thinkingLevel"], "xhigh");
    assert_eq!(tc_g4["includeThoughts"], true);
}

#[test]
fn gemini_crag_emits_zero_and_brand_neutral_custom_agent_profile_when_supported() {
    let mut crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-canary");
    crag_ctx.persona_preset = Some(CompactString::const_new("zero"));

    // 1. With acp_admission_v1=true AND acp_custom_agent_v1=true: emits zero + custom_agent_profile
    let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon-high",
        true,
    ));
    flat.directives
        .push(gateway_ir::SystemDirective::custom_leading(
            "User custom rule only.",
        ));
    flat.items.push(FlatItem::user_text(0, "hello"));
    flat.passthrough
        .extra_fields
        .insert("acp_admission_v1".to_owned(), Value::Bool(true));
    flat.passthrough
        .extra_fields
        .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
    flat.passthrough.extra_fields.insert(
        "custom_agent_profile".to_owned(),
        Value::String("coding-agent".to_owned()),
    );
    flat.after_parse();

    let out = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(flat)), &crag_ctx)
        .unwrap();
    let env = out
        .transport_envelope
        .as_ref()
        .expect("GeminiCrag must emit transport_envelope");
    assert_eq!(env["system_prompt_mode"], "zero");
    assert_eq!(env["custom_agent_profile"], "coding-agent");
    assert_eq!(
        env["body"]["systemInstruction"]["parts"][0]["text"],
        "User custom rule only."
    );

    // 1b. Rejects `crag-*` and third-party brand slugs, falling back to `coding-agent`,
    //     while accepting regular valid slugs.
    for rejected in [
        "crag-software-agent",
        "crag",
        "claude-helper",
        "codex_bot",
        "default",
    ] {
        let mut bad_flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-4-neon-high",
            true,
        ));
        bad_flat.items.push(FlatItem::user_text(0, "hi"));
        bad_flat
            .passthrough
            .extra_fields
            .insert("acp_admission_v1".to_owned(), Value::Bool(true));
        bad_flat
            .passthrough
            .extra_fields
            .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
        bad_flat.passthrough.extra_fields.insert(
            "custom_agent_profile".to_owned(),
            Value::String(rejected.to_owned()),
        );
        bad_flat.after_parse();
        let bad_out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(bad_flat)), &crag_ctx)
            .unwrap();
        let bad_env = bad_out.transport_envelope.as_ref().unwrap();
        assert_eq!(
            bad_env["custom_agent_profile"], "coding-agent",
            "rejected slug {rejected:?} must fall back to coding-agent"
        );
    }
    let mut regular_flat = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-4-neon-high",
        true,
    ));
    regular_flat.items.push(FlatItem::user_text(0, "hi"));
    regular_flat
        .passthrough
        .extra_fields
        .insert("acp_admission_v1".to_owned(), Value::Bool(true));
    regular_flat
        .passthrough
        .extra_fields
        .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
    regular_flat.passthrough.extra_fields.insert(
        "custom_agent_profile".to_owned(),
        Value::String("reviewer-helper".to_owned()),
    );
    regular_flat.after_parse();
    let regular_out = GeminiNativeBuilder::default()
        .fill(
            &AttemptDraft::from_shared(Arc::new(regular_flat)),
            &crag_ctx,
        )
        .unwrap();
    assert_eq!(
        regular_out.transport_envelope.as_ref().unwrap()["custom_agent_profile"],
        "reviewer-helper"
    );

    // 1c. Shared golden vectors (`test/fixtures/gemini-custom-agent-profile-golden.json`):
    //     this crate keeps its own copy of the validator, so it must agree with the SSOT.
    let fixture_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../test/fixtures/gemini-custom-agent-profile-golden.json");
    let golden: Value =
        serde_json::from_str(&std::fs::read_to_string(&fixture_path).unwrap()).unwrap();
    for v in golden["vectors"].as_array().unwrap() {
        let input = v["input"].as_str().unwrap();
        let mut gf = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-4-neon-high",
            true,
        ));
        gf.items.push(FlatItem::user_text(0, "hi"));
        gf.passthrough
            .extra_fields
            .insert("custom_agent_profile".to_owned(), json!(input));
        gf.after_parse();
        assert_eq!(
            resolve_brand_neutral_custom_agent_profile(&AttemptDraft::from_shared(Arc::new(gf))),
            v["normalized"].as_str().unwrap(),
            "golden vector {}",
            v["id"]
        );
    }

    // 2. Older payload with acp_admission_v1=true and NO acp_custom_agent_v1: omits both keys
    let mut old_flat = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gemini-4-neon-high",
        true,
    ));
    old_flat.items.push(FlatItem::user_text(0, "hello"));
    old_flat
        .passthrough
        .extra_fields
        .insert("acp_admission_v1".to_owned(), Value::Bool(true));
    old_flat.after_parse();

    let old_out = GeminiNativeBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(old_flat)), &crag_ctx)
        .unwrap();
    let old_env = old_out
        .transport_envelope
        .as_ref()
        .expect("GeminiCrag must emit transport_envelope");
    assert!(old_env.get("system_prompt_mode").is_none());
    assert!(old_env.get("custom_agent_profile").is_none());
}

#[test]
fn gemini_crag_zero_mode_preserves_inline_image_and_image_generation_bridge() {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    let build_env = |preset: &str, with_image_gen: bool| {
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-img");
        ctx.persona_preset = Some(CompactString::from(preset));
        let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
            if with_image_gen {
                WireProtocol::OpenAiResponses
            } else {
                WireProtocol::Gemini
            },
            "gemini-3.1-flash-image",
            true,
        ));
        flat.directives
            .push(gateway_ir::SystemDirective::custom_leading(
                "Describe images accurately in one word.",
            ));
        flat.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Media(gateway_ir::FlatMedia {
                kind: gateway_ir::MediaKind::Image,
                media_type: CompactString::const_new("image/png"),
                source: gateway_ir::MediaSource::Base64 {
                    data: png_b64.to_owned(),
                },
                filename: None,
                detail: None,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
                media_options: None,
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        flat.items
            .push(FlatItem::user_text(0, "What letter is shown?"));
        if with_image_gen {
            flat.tools.push(gateway_ir::FlatToolDef {
                custom_tool: false,
                name: "image_generation".to_owned(),
                description: None,
                input_schema: Value::Null,
                strict: None,
                defer_loading: false,
                eager_input_streaming: None,
                cache_ttl: None,
                cache_scope: None,
                server_tool_type: Some(CompactString::const_new("image_generation")),
                raw_server_spec: Some(json!({ "type": "image_generation" })),
                namespace: None,
                namespace_description: None,
                namespace_raw_name: None,
            });
            flat.passthrough.extra_fields.insert(
                "generationConfig".to_owned(),
                json!({ "responseModalities": ["IMAGE"], "imageConfig": { "aspectRatio": "1:1" } }),
            );
        }
        flat.passthrough
            .extra_fields
            .insert("acp_admission_v1".to_owned(), Value::Bool(true));
        flat.passthrough
            .extra_fields
            .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
        flat.passthrough.extra_fields.insert(
            "custom_agent_profile".to_owned(),
            Value::String("coding-agent".to_owned()),
        );
        flat.after_parse();
        GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat)), &ctx)
            .unwrap()
            .transport_envelope
            .unwrap()
    };

    // 1. Multimodal inlineData input + custom system prompt in zero vs official_full
    let off_img = build_env("official_full", false);
    let zero_img = build_env("zero", false);
    assert_eq!(zero_img["system_prompt_mode"], "zero");
    assert_eq!(zero_img["custom_agent_profile"], "coding-agent");
    assert_eq!(
        zero_img["body"]["contents"], off_img["body"]["contents"],
        "zero mode must preserve inlineData contents identically to official_full"
    );
    assert_eq!(
        zero_img["body"]["contents"][0]["parts"][0]["inlineData"]["data"],
        png_b64
    );

    // 2. OpenAI `image_generation` tool bridge in zero vs official_full (`["TEXT", "IMAGE"]`)
    let off_gen = build_env("official_full", true);
    let zero_gen = build_env("zero", true);
    assert_eq!(zero_gen["system_prompt_mode"], "zero");
    assert_eq!(zero_gen["custom_agent_profile"], "coding-agent");
    assert_eq!(
        zero_gen["body"]["generationConfig"], off_gen["body"]["generationConfig"],
        "zero mode must bridge image_generation identically to official_full"
    );
    assert_eq!(
        zero_gen["body"]["generationConfig"]["responseModalities"],
        json!(["TEXT", "IMAGE"])
    );
    assert!(
        zero_gen["body"].get("tools").is_none(),
        "image_generation server tool must not leak into Gemini tools[]"
    );

    // 3. Explicit Gemini `responseModalities: ["IMAGE"]` + `imageConfig` in zero vs official_full
    let build_explicit_img = |preset: &str| {
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-img-explicit");
        ctx.persona_preset = Some(CompactString::from(preset));
        let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3.1-flash-image",
            true,
        ));
        flat.directives
            .push(gateway_ir::SystemDirective::custom_leading(
                "Draw a crisp red letter A.",
            ));
        flat.items.push(FlatItem::user_text(0, "Generate now."));
        flat.passthrough.gemini_generation_config = Some(json!({
            "responseModalities": ["IMAGE"],
            "imageConfig": { "aspectRatio": "1:1" }
        }));
        flat.passthrough
            .extra_fields
            .insert("acp_admission_v1".to_owned(), Value::Bool(true));
        flat.passthrough
            .extra_fields
            .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
        flat.passthrough.extra_fields.insert(
            "custom_agent_profile".to_owned(),
            Value::String("coding-agent".to_owned()),
        );
        flat.after_parse();
        GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat)), &ctx)
            .unwrap()
            .transport_envelope
            .unwrap()
    };
    let off_explicit = build_explicit_img("official_full");
    let zero_explicit = build_explicit_img("zero");
    assert_eq!(zero_explicit["system_prompt_mode"], "zero");
    assert_eq!(zero_explicit["custom_agent_profile"], "coding-agent");
    assert_eq!(
        zero_explicit["body"]["generationConfig"],
        off_explicit["body"]["generationConfig"]
    );
    assert_eq!(
        zero_explicit["body"]["generationConfig"]["responseModalities"],
        json!(["IMAGE"])
    );
}

#[test]
fn gemini_native_maps_responses_builtin_client_tools_calls_and_outputs() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let body = json!({
        "model": "gemini-2.5-pro",
        "tools": [
            { "type": "local_shell" },
            { "type": "apply_patch" },
            { "type": "computer" },
            { "type": "tool_search" }
        ],
        "input": [
            { "type": "message", "role": "user", "content": "run shell" },
            { "type": "local_shell_call", "call_id": "ls_1", "action": { "type": "exec", "command": ["pwd"] } },
            { "type": "local_shell_call_output", "call_id": "ls_1", "output": "/workspace" },
            { "type": "apply_patch_call", "call_id": "ap_1", "operation": { "type": "create_file", "path": "f.txt", "diff": "hello" } },
            { "type": "apply_patch_call_output", "call_id": "ap_1", "status": "completed", "output": "created" }
        ]
    });
    let req = OpenAiResponsesWireParser
        .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::GeminiCrag, "gem-env-1");
    let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
    let out_body = &out.transport_envelope.as_ref().expect("transport_envelope")["body"];
    let decls = out_body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find_map(|t| t.get("functionDeclarations").and_then(Value::as_array))
        .expect("functionDeclarations");
    let names: Vec<&str> = decls.iter().filter_map(|d| d["name"].as_str()).collect();
    assert_eq!(
        names,
        vec!["local_shell", "apply_patch", "computer", "tool_search"]
    );

    let contents = out_body["contents"].as_array().expect("contents");
    let has_fc = contents.iter().any(|c| {
        c["role"] == "model"
            && c["parts"].as_array().is_some_and(|ps| {
                ps.iter()
                    .any(|p| p["functionCall"]["name"] == "local_shell")
            })
    });
    let has_fr = contents.iter().any(|c| {
        c["role"] == "user"
            && c["parts"].as_array().is_some_and(|ps| {
                ps.iter()
                    .any(|p| p["functionResponse"]["name"] == "apply_patch")
            })
    });
    assert!(has_fc, "missing local_shell functionCall in {contents:?}");
    assert!(
        has_fr,
        "missing apply_patch functionResponse in {contents:?}"
    );
}

#[test]
fn gemini_decoder_extracts_cache_write_tokens_camel_and_snake_case() {
    // 1. camelCase `usageMetadata` with `cachedWriteTokens` — aligns with Node `normalizeGeminiUsage`:
    // `input_tokens = promptTokenCount - cachedContentTokenCount` (does NOT subtract cache write).
    let mut dec_camel = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut evs = Vec::new();
    dec_camel
        .decode_chunk(
            None,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":400,"cachedWriteTokens":250,"candidatesTokenCount":30,"thoughtsTokenCount":20,"totalTokenCount":1300}}"#,
            &mut evs,
        )
        .unwrap();
    dec_camel.finish(&mut evs).unwrap();
    let usage = evs
        .iter()
        .rev()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected Usage event");
    assert_eq!(usage.input_tokens, Some(600));
    assert_eq!(usage.output_tokens, Some(50));
    assert_eq!(usage.cache_read_input_tokens, Some(400));
    assert_eq!(usage.cache_creation_input_tokens, Some(250));
    assert_eq!(usage.reasoning_tokens, Some(20));

    // 2. camelCase `cacheCreationInputTokenCount`
    let mut dec_alt = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut evs_alt = Vec::new();
    dec_alt
        .decode_chunk(
            None,
            r#"{"usageMetadata":{"promptTokenCount":500,"cachedContentTokenCount":100,"cacheCreationInputTokenCount":120,"candidatesTokenCount":15}}"#,
            &mut evs_alt,
        )
        .unwrap();
    let usage_alt = evs_alt
        .iter()
        .rev()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected Usage event");
    assert_eq!(usage_alt.input_tokens, Some(400));
    assert_eq!(usage_alt.cache_read_input_tokens, Some(100));
    assert_eq!(usage_alt.cache_creation_input_tokens, Some(120));

    // 3. snake_case `usage_metadata` with `cached_write_tokens` and `cache_creation_input_tokens`
    let mut dec_snake = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut evs_snake = Vec::new();
    dec_snake
        .decode_chunk(
            None,
            r#"{"usage_metadata":{"prompt_token_count":900,"cached_content_token_count":200,"cached_write_tokens":180,"candidates_token_count":40,"thoughts_token_count":10,"total_token_count":1130}}"#,
            &mut evs_snake,
        )
        .unwrap();
    let usage_snake = evs_snake
        .iter()
        .rev()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected snake_case Usage event");
    assert_eq!(usage_snake.input_tokens, Some(700));
    assert_eq!(usage_snake.output_tokens, Some(50));
    assert_eq!(usage_snake.cache_read_input_tokens, Some(200));
    assert_eq!(usage_snake.cache_creation_input_tokens, Some(180));
    assert_eq!(usage_snake.reasoning_tokens, Some(10));

    let mut dec_snake2 = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
    let mut evs_snake2 = Vec::new();
    dec_snake2
        .decode_chunk(
            None,
            r#"{"usageMetadata":{"prompt_token_count":600,"cache_creation_input_tokens":95,"candidates_token_count":12}}"#,
            &mut evs_snake2,
        )
        .unwrap();
    let usage_snake2 = evs_snake2
        .iter()
        .rev()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected snake_case cache_creation_input_tokens Usage event");
    assert_eq!(usage_snake2.input_tokens, Some(600));
    assert_eq!(usage_snake2.cache_creation_input_tokens, Some(95));
}

#[test]
fn gemini_helium_and_alias_normalize_and_preserve_minimal_and_xhigh() {
    assert_eq!(
        normalize_gemini_model_and_effort("gemini-4-Helium"),
        ("gemini-helium".to_owned(), None)
    );
    assert_eq!(
        normalize_gemini_model_and_effort("models/gemini-4-Helium(xhigh)"),
        ("gemini-helium".to_owned(), Some("xhigh".to_owned()))
    );
    assert_eq!(
        normalize_gemini_model_and_effort("gemini-Helium-High"),
        ("gemini-helium-high".to_owned(), None)
    );
    assert_eq!(
        normalize_gemini_model_and_effort("gemini-4-Helium-minimal"),
        ("gemini-helium-minimal".to_owned(), None)
    );

    let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-helium");
    for (raw_model, level, expected_level) in [
        ("gemini-4-Helium", "xhigh", "xhigh"),
        ("gemini-Helium", "minimal", "minimal"),
        ("gemini-helium", "high", "high"),
    ] {
        let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            raw_model,
            false,
        ));
        flat.params.thinking = ThinkingMode::Level {
            level: CompactString::const_new(level),
        };
        flat.items.push(FlatItem::user_text(0, "hi"));
        flat.after_parse();
        let out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat)), &crag_ctx)
            .unwrap();
        let val = serde_json::to_value(&out.payload).unwrap();
        assert_eq!(val["model"], "gemini-helium");
        assert_eq!(
            val["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            expected_level
        );
        assert!(
            val["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );
    }
}

#[test]
fn admin_acp_reject_override_uses_admin_ceiling_per_turn() {
    // #4579: admin `acp_overrides` reject wins over the default `truncate`, and the admin byte
    // ceiling is used as configured (direct-CCPA workers carry > 190000 byte turns intact).
    let single = |text_bytes: usize| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro",
            true,
        ));
        req.items
            .push(FlatItem::user_text(0, "a".repeat(text_bytes)));
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };
    let admin = |max: u64| {
        json!({ "gemini": { "acp_overrides": {
            "max_acp_prompt_text_bytes": max,
            "prompt_overflow_policy": "reject",
        } } })
    };
    let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    let draft = single(260_000);

    assert!(GeminiNativeBuilder::default().fill(&draft, &ctx).is_ok());
    assert!(
        GeminiNativeBuilder::default()
            .with_routing_acp_overrides(&admin(1_048_576))
            .fill(&draft, &ctx)
            .is_ok()
    );

    let err = GeminiNativeBuilder::default()
        .with_routing_acp_overrides(&admin(200_000))
        .fill(&draft, &ctx)
        .unwrap_err();
    let BuildError::InvalidDraft(msg) = err else {
        panic!("expected InvalidDraft, got {err:?}");
    };
    assert!(
        msg.contains("(260000)") && msg.contains("limit (200000, policy=Reject)"),
        "{msg}"
    );

    // Reject is per user turn: history totalling > 200000 with every turn under it still passes.
    let mut multi = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-3-pro",
        true,
    ));
    multi
        .items
        .push(FlatItem::user_text(0, "a".repeat(150_000)));
    multi
        .items
        .push(FlatItem::assistant_text(1, "b".repeat(150_000)));
    multi
        .items
        .push(FlatItem::user_text(2, "c".repeat(150_000)));
    multi.after_parse();
    assert!(
        GeminiNativeBuilder::default()
            .with_routing_acp_overrides(&admin(200_000))
            .fill(&AttemptDraft::from_shared(Arc::new(multi)), &ctx)
            .is_ok()
    );
}

#[test]
fn legacy_acp_policy_reject_without_acp_overrides_is_unchanged() {
    // No `acp_overrides`: the legacy `acp_policy` reject keeps its own ceiling and whole-payload
    // check, for both plain and `/compact` requests.
    let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    let build = |turns: &[(FlatRole, usize)], max: u64, compact: bool| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro",
            true,
        ));
        for (i, (role, n)) in turns.iter().enumerate() {
            let text = "a".repeat(*n);
            req.items.push(match role {
                FlatRole::User => FlatItem::user_text(i as u32, text),
                _ => FlatItem::assistant_text(i as u32, text),
            });
        }
        req.passthrough.extra_fields.insert(
            "acp_policy".to_owned(),
            json!({ "max_acp_prompt_text_bytes": max, "prompt_overflow_policy": "reject" }),
        );
        if compact {
            req.passthrough
                .extra_fields
                .insert("is_compact".to_owned(), json!(true));
        }
        req.after_parse();
        GeminiNativeBuilder::default().fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
    };

    assert!(build(&[(FlatRole::User, 260_000)], 1_048_576, false).is_ok());
    let compact = build(&[(FlatRole::User, 260_000)], 1_048_576, true).unwrap();
    assert!(measure_acp_prompt_text_bytes(&compact.payload) >= 260_000);
    let three = [
        (FlatRole::User, 150_000),
        (FlatRole::Assistant, 150_000),
        (FlatRole::User, 150_000),
    ];
    assert!(matches!(
        build(&three, 190_000, false),
        Err(BuildError::InvalidDraft(_))
    ));

    // Admin `acp_overrides` and a legacy `acp_policy` together: the admin byte ceiling wins in
    // both directions, for plain and `/compact` requests.
    let both = |admin_max: u64, legacy_max: u64, compact: bool| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "a".repeat(260_000)));
        req.passthrough.extra_fields.insert(
            "acp_policy".to_owned(),
            json!({ "max_acp_prompt_text_bytes": legacy_max, "prompt_overflow_policy": "truncate" }),
        );
        if compact {
            req.passthrough
                .extra_fields
                .insert("is_compact".to_owned(), json!(true));
        }
        req.after_parse();
        let routing = json!({ "gemini": { "acp_overrides": {
            "max_acp_prompt_text_bytes": admin_max,
            "prompt_overflow_policy": "reject",
        } } });
        GeminiNativeBuilder::default()
            .with_routing_acp_overrides(&routing)
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
    };
    assert!(matches!(
        both(200_000, 1_048_576, false),
        Err(BuildError::InvalidDraft(_))
    ));
    assert!(both(1_048_576, 190_000, false).is_ok());
    let compact = both(1_048_576, 190_000, true).unwrap();
    assert!(measure_acp_prompt_text_bytes(&compact.payload) >= 260_000);
}

#[test]
fn provider_result_diag_logs_flags_and_codes_but_no_free_text() {
    let frame = json!({
        "finish_reason": "MALFORMED_FUNCTION_CALL",
        "provider_complete": true,
        "visible_output": false,
        "session_mode": "customer said something",
        "usage": {"input_tokens": 1},
    });
    assert_eq!(
        provider_result_diag(frame.as_object().unwrap()),
        "finish_reason=MALFORMED_FUNCTION_CALL,provider_complete=true,visible_output=false,session_mode=other"
    );
}
