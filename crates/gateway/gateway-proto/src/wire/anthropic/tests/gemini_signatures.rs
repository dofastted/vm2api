use super::*;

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

#[test]
fn gemini_pure_text_sse_preserves_thought_signature_with_and_without_thinking() {
    let real_sig = "CiQBIx_gemini_text_sig_for_anthropic_sse_v1";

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
fn gemini_signature_does_not_acquire_an_anthropic_owner() {
    let sig = "CiQBIx_gemini_not_anthropic_5577";
    let (_, _, body) = run_anthropic_sse_and_json_4159(vec![
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "plan".into(),
        },
        FlatStreamEvent::ThinkingSignature {
            index: 0,
            signature: VendorSignature::new(VendorProto::Gemini, Some("gem-5577".into()), sig),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]);
    assert_eq!(body["content"][0]["signature"], sig);
    assert_eq!(lookup_anthropic_signature_owner(sig), None);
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
