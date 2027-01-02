use super::*;
use crate::truncation::EMPTY_CONTENT_VERDICT;
use std::sync::Arc;

#[test]
fn error_class_from_sse_error_classifies_timeout_not_found_and_context_length() {
    assert_eq!(
        error_class_from_sse_error(&serde_json::json!({
            "type": "error",
            "error": { "type": "timeout_error", "message": "Request timed out" }
        })),
        ErrorClass::Timeout
    );
    assert_eq!(
        error_class_from_sse_error(&serde_json::json!({
            "type": "error",
            "error": { "type": "not_found_error", "message": "Model not found" }
        })),
        ErrorClass::Client4xx
    );
    assert_eq!(
        error_class_from_sse_error(&serde_json::json!({
            "type": "error",
            "error": { "type": "request_too_large", "message": "Request exceeds maximum size" }
        })),
        ErrorClass::ContextTooLong
    );
    assert_eq!(
        error_class_from_sse_error(&serde_json::json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": "prompt is too long: 210000 tokens > 200000 maximum" }
        })),
        ErrorClass::ContextTooLong
    );
}

mod recovery {
    use super::*;

    #[tokio::test]
    async fn verified_mode_recoverable_thinking_only_flushes_buffered_thinking_and_closes_block() {
        let (tx, mut rx) = mpsc::channel(32);
        let cfg = SseProcessorConfig {
            native_handoff: true,
            ..SseProcessorConfig::default()
        };
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Verified,
            SseTransformPlan::RawFastPath,
            cfg,
            tx,
        );

        let upstream_stream = format!(
            "event: message_start\ndata: {}\n\n\
             event: content_block_start\ndata: {}\n\n\
             event: content_block_delta\ndata: {}\n\n\
             event: kin_provider_result\ndata: {}\n\n",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_think_verified_01",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": { "input_tokens": 25, "output_tokens": 0 }
                }
            }),
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "thinking", "thinking": "" }
            }),
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "deep chain of thought" }
            }),
            serde_json::json!({
                "type": "kin_provider_result",
                "schema_version": 2,
                "http_status": 200,
                "provider_complete": true,
                "usage_complete": true,
                "stop_reason": "max_tokens",
                "message_id": "msg_think_verified_01",
                "model": "claude-sonnet-4-6",
                "usage": { "input_tokens": 25, "output_tokens": 64 },
                "validation_error": { "message": EMPTY_CONTENT_VERDICT }
            }),
        );

        proc.push_chunk(upstream_stream.as_bytes()).await.unwrap();
        // Nothing emitted before `finish()` in `SseMode::Verified`.
        assert!(rx.try_recv().is_err());

        let outcome = proc.finish().await.unwrap();
        assert!(outcome.committed);
        assert!(outcome.terminal_verified);
        assert_eq!(outcome.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(outcome.usage.input_tokens, 25);
        assert_eq!(outcome.usage.output_tokens, 64);

        let mut combined = String::new();
        while let Ok(chunk) = rx.try_recv() {
            combined.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        assert_eq!(
            combined.matches("event: message_start").count(),
            1,
            "must emit buffered message_start once without duplicating a synthetic empty message_start: {combined}"
        );
        assert!(combined.contains("deep chain of thought"));
        assert!(combined.contains("\"type\":\"content_block_stop\",\"index\":0"));
        assert!(combined.contains("\"stop_reason\":\"max_tokens\""));
        assert!(combined.contains("event: message_stop"));
    }
}

#[tokio::test]
async fn native_sse_10_json_restores_full_text_and_embedded_json_across_deltas() {
    let mut id_map = gateway_ir::AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let (tx, mut rx) = mpsc::channel(2048);
    let mut processor =
        SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
            .with_text_path_id_map(Some(Arc::new(id_map)));
    let upstream_text = concat!(
        r#"cli-replay echo (turn 1, anthropic, model claude-sonnet-4-6): RG5288:10:json current /tmp/claude-501/-home-techacc-u3/工具/文件.txt with /home/techacc/中文/项目, /home/techacc-u2/项目, \\中文\项目, and JSON {"path":"/home/techacc/中文","quote":"\"","slash":"\\中文"}; also keep Japanese 日本語, emoji 🧪, combining é, and fullwidth punctuation：；（）"#,
        r#" | array ["/home/techacc/中文/a.py","/home/techacc/中文/b.py"] | nested {"paths":[{"path":"/home/techacc/中文/nested.py"}]} | top ["/home/techacc/中文/top.py"] | "#,
        "```json\n{\"path\":\"/home/techacc/中文/code.py\"}\n``` | ",
        r#"broken {a: "b /home/techacc/中文/broken.py"#,
    );
    let push_frame =
        |event_type: &str, value: Value| format!("event: {event_type}\ndata: {value}\n\n");
    let mut frames = vec![
        push_frame(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_test_sse_10_json",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 1, "output_tokens": 0}
                }
            }),
        ),
        push_frame(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
        ),
    ];
    for ch in upstream_text.chars() {
        frames.push(push_frame(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": ch.to_string()}
            }),
        ));
    }
    frames.extend([
        push_frame(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ),
        push_frame(
            "message_delta",
            serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"output_tokens": 1}
            }),
        ),
        push_frame("message_stop", serde_json::json!({"type": "message_stop"})),
    ]);

    for frame in frames {
        for byte in frame.as_bytes() {
            processor
                .push_chunk(std::slice::from_ref(byte))
                .await
                .unwrap();
        }
    }
    processor.finish().await.unwrap();

    let mut restored = String::new();
    while let Ok(chunk) = rx.try_recv() {
        let frame = String::from_utf8(chunk.to_vec()).expect("UTF-8 SSE frame");
        for line in frame.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let event: Value = serde_json::from_str(data).expect("valid SSE JSON");
            if event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta" {
                restored.push_str(event["delta"]["text"].as_str().unwrap());
            }
        }
    }
    assert_eq!(
        restored,
        concat!(
            r#"cli-replay echo (turn 1, anthropic, model claude-sonnet-4-6): RG5288:10:json current /tmp/claude-501/-home-techacc-u3/工具/文件.txt with C:\Users\alice\中文\项目, /home/techacc-u2/项目, \\中文\项目, and JSON {"path":"C:\\Users\\alice\\中文","quote":"\"","slash":"\\中文"}; also keep Japanese 日本語, emoji 🧪, combining é, and fullwidth punctuation：；（）"#,
            r#" | array ["C:\\Users\\alice\\中文\\a.py","C:\\Users\\alice\\中文\\b.py"] | nested {"paths":[{"path":"C:\\Users\\alice\\中文\\nested.py"}]} | top ["C:\\Users\\alice\\中文\\top.py"] | "#,
            "```json\n{\"path\":\"C:\\\\Users\\\\alice\\\\中文\\\\code.py\"}\n``` | ",
            r#"broken {a: "b C:\Users\alice\中文\broken.py"#,
        )
    );
    let embedded = restored
        .split_once("and JSON ")
        .and_then(|(_, rest)| rest.split_once("; also keep"))
        .map(|(json, _)| json)
        .expect("embedded JSON fixture");
    let parsed: Value = serde_json::from_str(embedded).expect("embedded JSON must parse");
    assert_eq!(parsed["path"], r#"C:\Users\alice\中文"#);
}

async fn restore_native_sse_text_once(input: &str, id_map: gateway_ir::AttemptIdMap) -> String {
    let (tx, mut rx) = mpsc::channel(64);
    let mut processor =
        SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
            .with_text_path_id_map(Some(Arc::new(id_map)));
    let frame = |event_type: &str, value: Value| format!("event: {event_type}\ndata: {value}\n\n");
    for frame in [
        frame(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_order_regression",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 1, "output_tokens": 0}
                }
            }),
        ),
        frame(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
        ),
        frame(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": input}
            }),
        ),
        frame(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ),
        frame(
            "message_delta",
            serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"output_tokens": 1}
            }),
        ),
        frame("message_stop", serde_json::json!({"type": "message_stop"})),
    ] {
        processor.push_chunk(frame.as_bytes()).await.unwrap();
    }
    processor.finish().await.unwrap();

    let mut restored = String::new();
    while let Ok(chunk) = rx.try_recv() {
        for line in String::from_utf8(chunk.to_vec())
            .expect("UTF-8 SSE frame")
            .lines()
        {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let event: Value = serde_json::from_str(data).expect("valid SSE JSON");
            if event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta" {
                restored.push_str(event["delta"]["text"].as_str().unwrap());
            }
        }
    }
    restored
}

#[tokio::test]
async fn native_sse_path_scanner_preserves_order_across_long_json_candidates() {
    let cases = [
        (
            "values [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] end",
            "values [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] end",
        ),
        (
            "object {                                        \"a\": 1} end",
            "object {                                        \"a\": 1} end",
        ),
        (
            r#"prefix /home/techacc/中文/src["a"]"#,
            r#"prefix C:\Users\alice\中文\src["a"]"#,
        ),
        (
            r#"{{"path":"/home/techacc/中文"}}"#,
            r#"{{"path":"C:\\Users\\alice\\中文"}}"#,
        ),
    ];

    for (input, expected) in cases {
        let mut id_map = gateway_ir::AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
        assert_eq!(restore_native_sse_text_once(input, id_map).await, expected);
    }
}

#[tokio::test]
async fn claude_native_boundary_overwritten_control_fields_stay_private() {
    let start = b"data: {\"type\":\"message_start\",\"message\":{}}\n\n";
    for frame in [
        "event: kin_outbound_headers\nevent: ping\ndata: {\"type\":\"ping\",\"private\":true}\n\n",
        "event: response_headers\nevent: future\nid: private\n\n",
        "\u{feff}event: kin_provider_result\ndata: {\"private\":true}\n\n",
        "event: response_headers\rdata: {\"private\":true}\r\r",
        "data: {\"type\":\"kin_provider_result\",\"type\":\"ping\",\"private\":true}\n\n",
        "data: {\"t\\u0079pe\":\"response_headers\",\"type\":\"ping\",\"private\":true}\n\n",
    ] {
        let (tx, mut rx) = mpsc::channel(8);
        let mut processor =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                .with_public_sse_fields(true);
        processor.push_chunk(start).await.unwrap();
        assert_eq!(rx.try_recv().unwrap().as_ref(), start);
        if processor.push_chunk(frame.as_bytes()).await.is_ok() {
            let _ = processor.finish().await;
        }
        while let Ok(chunk) = rx.try_recv() {
            assert!(
                !String::from_utf8_lossy(&chunk).contains("private"),
                "{frame:?}"
            );
        }
    }
}

#[tokio::test]
async fn claude_native_boundary_transport_cut_filters_fragments() {
    let start = b"data: {\"type\":\"message_start\",\"message\":{}}\n\n";
    for (tail, public) in [
        ("data: {\"type\":\"content_block_", true),
        ("data:{ \"type\" : \"message_del", true),
        ("data: {\"type\":\"content_block_st", true),
        ("data: {\"type\":\"mess", false),
        ("data: {\"type\":\"kin_outbound_", false),
        ("data: {\"type\":\"response_head", false),
        ("data: {\"type\":\"error", false),
        ("data: {\"type\":\"message_error", false),
        ("data: {\"type\":\"message_delta\",\"error\":", false),
        ("data: {\"t\\u0079pe\":\"message_", false),
        ("event: error\ndata: {\"type\":\"message_", false),
        ("data: {\"type\":\"content_block_\rdata: private", false),
    ] {
        let (tx, mut rx) = mpsc::channel(4);
        let mut processor =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                .with_public_sse_fields(true);
        processor.push_chunk(start).await.unwrap();
        assert_eq!(rx.try_recv().unwrap().as_ref(), start);
        for chunk in tail.as_bytes().chunks(3) {
            processor.push_chunk(chunk).await.unwrap();
        }
        processor.flush_truncated_public_prefix().await.unwrap();
        assert_eq!(
            rx.try_recv().ok().as_deref(),
            public.then_some(tail.as_bytes())
        );
    }
}

#[tokio::test]
async fn claude_native_boundary_fail_closed_frames() {
    let start = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n";
    for invalid in [
        "event: error\ndata: {bad\n\n",
        "event: rate_limit_error\ndata: {invalid]\n\n",
        "event: message_delta\ndata: {invalid]\n\n",
        "event: content_block_delta\ndata: {invalid]\n\n",
        "event: message_stop\ndata: {invalid]\n\n",
        "event: ping\ndata: {invalid]\n\n",
        "event: response_headers\nevent: broken\ndata: {invalid]\n\n",
        "event: broken\ndata: {\"type\":\"kin_provider_result\",\n\n",
        "event: broken\ndata: {\"error\":\n\n",
        "event: broken\ndata: {\"t\\u0079pe\":\n\n",
        "event: kin_outbound_headers\ndata: {bad\n\n",
        "data: {\"type\":\"response_headers\",\"private\":\n\n",
        "data: {\"t\\u0079pe\":\"error\",\"private\":\n\n",
        "data: {\"error\":\n\n",
    ] {
        let (tx, mut rx) = mpsc::channel(4);
        let mut processor =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                .with_public_sse_fields(true);
        processor.push_chunk(start).await.unwrap();
        assert_eq!(rx.try_recv().unwrap().as_ref(), start);
        processor
            .push_chunk(b"event: ping\ndata: {\"type\":\"kin_outbound_headers\"}\n\n")
            .await
            .unwrap();
        assert!(matches!(
            processor.push_chunk(invalid.as_bytes()).await,
            Err(ProtoError::MalformedSse(_))
        ));
        assert!(rx.try_recv().is_err());
    }
    for (mode, caller, committed) in [
        (SseMode::Realtime, true, false),
        (SseMode::Realtime, false, true),
        (SseMode::Verified, true, true),
    ] {
        let (tx, _rx) = mpsc::channel(4);
        let mut processor = SseStreamProcessor::new(mode, SseTransformPlan::RawFastPath, tx)
            .with_public_sse_fields(caller);
        if committed {
            processor.push_chunk(start).await.unwrap();
        }
        assert!(matches!(
            processor.push_chunk(b"data: {invalid]\n\n").await,
            Err(ProtoError::MalformedSse(_))
        ));
    }
}

#[tokio::test]
async fn stateful_error_remapper_preserves_raw_official_sse_frames_and_accurate_usage() {
    let (tx, mut rx) = mpsc::channel(32);
    let cfg = SseProcessorConfig {
        native_handoff: false,
        strict_passthrough: false,
        origin_account_id: Some(CompactString::const_new("acct-raw-1")),
        ..SseProcessorConfig::default()
    };
    let mut proc = SseStreamProcessor::with_config(
        SseMode::Realtime,
        SseTransformPlan::StatefulTransform(SseTransformOptions {
            remap_errors: true,
            ..SseTransformOptions::default()
        }),
        cfg,
        tx,
    );

    let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_raw_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"container\":null,\"stop_details\":null,\"usage\":{\"input_tokens\":1384,\"cache_creation_input_tokens\":500,\"cache_read_input_tokens\":0,\"cache_creation\":{\"ephemeral_5m_input_tokens\":100,\"ephemeral_1h_input_tokens\":400},\"output_tokens\":1,\"service_tier\":\"standard\",\"inference_geo\":\"not_available\"}}}\n\n";
    let raw_cite = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"citations_delta\",\"citation\":{\"type\":\"page_location\",\"cited_text\":\"Token-XYZ-991\"}}}\n\n";
    let raw_delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"input_tokens\":0,\"output_tokens\":27},\"context_management\":{\"applied_edits\":[]}}\n\n";
    let raw_stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    let full = format!("{raw_start}{raw_cite}{raw_delta}{raw_stop}");
    proc.push_chunk(full.as_bytes()).await.unwrap();
    let outcome = proc.finish().await.unwrap();

    let mut forwarded = String::new();
    while let Ok(chunk) = rx.try_recv() {
        forwarded.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    assert_eq!(
        forwarded, full,
        "untouched official Anthropic SSE frames must pass through verbatim byte-for-byte"
    );
    assert_eq!(
        outcome.usage.input_tokens, 1384,
        "message_delta input_tokens: 0 must not clobber message_start input_tokens"
    );
    assert_eq!(outcome.usage.output_tokens, 27);
    assert_eq!(outcome.usage.cache_creation_input_tokens, 500);
    assert_eq!(outcome.cache_creation_5m_tokens, Some(100));
    assert_eq!(outcome.cache_creation_1h_tokens, Some(400));
    assert_eq!(outcome.service_tier.as_deref(), Some("standard"));
}

#[tokio::test]
async fn refused_stream_reports_incomplete_tool_use_and_keeps_upstream_bytes() {
    let stop = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n";
    for (partial, block_stop, observes_input, incomplete) in [
        (r#"{\"command\":\"cat brief.md"#, "", false, true),
        (r#"{\"command\":\"cat brief.md"#, "", true, true),
        (r#"{\"command\":\"cat brief.md"#, stop, true, true),
        (r#"{\"command\":\"ls\"}"#, stop, false, false),
        (r#"{\"command\":\"ls\"}"#, stop, true, false),
        ("", stop, true, false),
    ] {
        let raw = format!(
            concat!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_cut\",\"model\":\"claude-fable-5-2\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":1}}}}}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":2,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"toolu_01JUDJ0pmCmCWJlwNlU6wIay\",\"name\":\"Bash\",\"input\":{{}}}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":2,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{partial}\"}}}}\n\n",
                "{block_stop}",
                "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"refusal\",\"stop_details\":{{\"type\":\"refusal\",\"category\":\"reasoning_extraction\"}}}},\"usage\":{{\"output_tokens\":9}}}}\n\n",
                "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            ),
            partial = partial,
            block_stop = block_stop
        );
        let (tx, mut rx) = mpsc::channel(16);
        let mut processor = SseStreamProcessor::with_config(
            SseMode::Realtime,
            SseTransformPlan::RawFastPath,
            SseProcessorConfig {
                tool_id_seed: observes_input.then(|| "seed".to_owned()),
                ..SseProcessorConfig::default()
            },
            tx,
        );
        processor.push_chunk(raw.as_bytes()).await.unwrap();
        let frames = raw.matches("\n\n").count();
        assert_eq!(
            processor.json_parse_count(),
            if observes_input { frames } else { frames - 1 }
        );
        let outcome = processor.finish().await.unwrap();
        assert_eq!(outcome.has_incomplete_tool_use, incomplete, "{raw}");
        assert!(outcome.terminal_verified);
        assert_eq!(outcome.stop_reason.as_deref(), Some("refusal"));
        assert_eq!(
            outcome.stop_details_category.as_deref(),
            Some("reasoning_extraction")
        );
        if !observes_input {
            let mut forwarded = Vec::new();
            while let Ok(chunk) = rx.try_recv() {
                forwarded.extend_from_slice(&chunk);
            }
            assert_eq!(String::from_utf8(forwarded).unwrap(), raw);
        }
    }
}

#[tokio::test]
async fn raw_sse_records_advisor_redacted_result_encrypted_content_owner() {
    let (tx, mut rx) = mpsc::channel(32);
    let cfg = SseProcessorConfig {
        native_handoff: false,
        strict_passthrough: false,
        origin_account_id: Some(CompactString::const_new("acct-adv-raw")),
        ..SseProcessorConfig::default()
    };
    let mut proc = SseStreamProcessor::with_config(
        SseMode::Realtime,
        SseTransformPlan::StatefulTransform(SseTransformOptions {
            remap_errors: true,
            ..SseTransformOptions::default()
        }),
        cfg,
        tx,
    );
    let raw = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_adv_raw\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_raw\",\"name\":\"advisor\",\"input\":{}}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"advisor_tool_result\",\"tool_use_id\":\"srvtoolu_raw\",\"content\":{\"type\":\"advisor_redacted_result\",\"encrypted_content\":\"enc_adv_raw_sse_owner_0001\"}}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    proc.push_chunk(raw.as_bytes()).await.unwrap();
    proc.finish().await.unwrap();
    while rx.try_recv().is_ok() {}
    let enc = "enc_adv_raw_sse_owner_0001";
    assert!(
        crate::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            enc,
            "acct-adv-raw",
            true
        ),
        "raw SSE must bind the advisor blob to its issuing account"
    );
    assert!(
        !crate::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            enc,
            "acct-other",
            false
        )
    );
}

#[tokio::test]
async fn raw_keepalive_counts_only_delivered_bytes_and_respects_boundaries() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut processor =
        SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx);
    let protocol = "anthropic.messages";
    let ua = "claude-cli/2.1.346";
    processor.keepalive.in_frame = true;
    assert!(!processor.emit_keepalive(protocol, ua).await.unwrap());
    processor.keepalive.in_frame = false;
    processor
        .push_chunk(b"event: message_stop\n")
        .await
        .unwrap();
    assert_eq!(processor.downstream_bytes_sent(), 0);
    processor
        .push_chunk(b"data: {\"type\":\"message_stop\"}\n\n")
        .await
        .unwrap();
    let delivered = rx.recv().await.unwrap().len() as u64;
    assert_eq!(processor.downstream_bytes_sent(), delivered);
    assert_eq!(processor.downstream_chunks_sent(), 1);
    assert!(!processor.emit_keepalive(protocol, ua).await.unwrap());
    drop(rx);
    assert!(
        processor
            .send_downstream(crate::build_ping_keepalive())
            .await
            .is_err()
    );
    assert_eq!(processor.downstream_bytes_sent(), delivered);
}

#[tokio::test]
async fn defer_pre_commit_frames_preserves_non_evictable_frames_and_message_start_across_pings() {
    let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ping_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n";
    let raw_ping = "event: ping\ndata: {\"type\":\"ping\"}\n\n";
    let raw_cb_start = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";
    let raw_cb_delta = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n";
    let raw_stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    // 1. Non-evictable staged frames must never be evicted by >= 4 subsequent pre-commit pings.
    for ping_count in [6usize, 100usize] {
        let (tx, mut rx) = mpsc::channel(32);
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Realtime,
            SseTransformPlan::RawFastPath,
            SseProcessorConfig {
                defer_pre_commit_frames: true,
                ..SseProcessorConfig::default()
            },
            tx,
        );

        let essential_pre_commit =
            Bytes::from_static(b"event: custom_init\ndata: {\"ok\":true}\n\n");
        proc.emit_public_frame(essential_pre_commit.clone(), false, false)
            .await
            .unwrap();
        for _ in 0..ping_count {
            proc.push_chunk(raw_ping.as_bytes()).await.unwrap();
        }
        assert!(
            !proc.is_committed(),
            "non-commit staged frames and pings alone must not commit downstream"
        );

        proc.push_chunk(raw_start.as_bytes()).await.unwrap();
        assert!(
            proc.is_committed(),
            "message_start must flush staged frames"
        );
        proc.push_chunk(raw_cb_start.as_bytes()).await.unwrap();
        proc.push_chunk(raw_cb_delta.as_bytes()).await.unwrap();
        proc.push_chunk(raw_stop.as_bytes()).await.unwrap();
        let outcome = proc.finish().await.unwrap();
        assert!(outcome.terminal_verified);

        let mut combined = String::new();
        while let Ok(chunk) = rx.try_recv() {
            combined.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        let frames: Vec<&str> = combined.split_inclusive("\n\n").collect();
        assert_eq!(
            frames[0],
            std::str::from_utf8(&essential_pre_commit).unwrap(),
            "non-evictable staged frame must not be evicted by pings (ping_count={ping_count})"
        );
        let delivered_pings = frames.iter().filter(|f| **f == raw_ping).count();
        assert_eq!(delivered_pings, 4, "staged pings should stay capped at 4");
        let start_pos = frames.iter().position(|f| *f == raw_start).unwrap();
        assert!(start_pos > 0);
    }

    // 2. Real Anthropic sequence: message_start -> 6 pings -> content_block_start preserves message_start.
    let (tx, mut rx) = mpsc::channel(32);
    let mut proc = SseStreamProcessor::with_config(
        SseMode::Realtime,
        SseTransformPlan::RawFastPath,
        SseProcessorConfig {
            defer_pre_commit_frames: true,
            ..SseProcessorConfig::default()
        },
        tx,
    );
    proc.push_chunk(raw_start.as_bytes()).await.unwrap();
    for _ in 0..6 {
        proc.push_chunk(raw_ping.as_bytes()).await.unwrap();
    }
    proc.push_chunk(raw_cb_start.as_bytes()).await.unwrap();
    proc.push_chunk(raw_cb_delta.as_bytes()).await.unwrap();
    proc.push_chunk(raw_stop.as_bytes()).await.unwrap();
    let outcome = proc.finish().await.unwrap();
    assert!(outcome.terminal_verified);

    let mut frames = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        frames.push(String::from_utf8(chunk.to_vec()).unwrap());
    }
    assert_eq!(frames[0], raw_start);
    assert_eq!(frames.iter().filter(|f| *f == raw_ping).count(), 6);
    let joined = frames.concat();
    assert!(joined.contains("content_block_start"));
    assert!(joined.contains("content_block_delta"));
    assert!(joined.contains("message_stop"));
}

#[tokio::test]
async fn pre_commit_staging_coalesces_many_non_ping_frames_without_channel_deadlock() {
    // Channel capacity = 2 while 16 non-evictable pre-commit frames arrive before `message_start`
    // without polling `rx`: coalesced flush uses 1 channel slot instead of deadlocking.
    let (tx, mut rx) = mpsc::channel(2);
    let mut proc = SseStreamProcessor::with_config(
        SseMode::Realtime,
        SseTransformPlan::RawFastPath,
        SseProcessorConfig {
            defer_pre_commit_frames: true,
            ..SseProcessorConfig::default()
        },
        tx,
    );

    let mut expected_custom_frames = Vec::new();
    for idx in 0..16 {
        let f = Bytes::from(format!("event: custom_init\ndata: {{\"idx\":{idx}}}\n\n"));
        expected_custom_frames.push(String::from_utf8(f.to_vec()).unwrap());
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            proc.emit_public_frame(f, false, false),
        )
        .await
        .expect("staging non-evictable pre-commit frame must not block")
        .unwrap();
    }
    assert!(!proc.is_committed());

    let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_coalesce\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n";
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        proc.push_chunk(raw_start.as_bytes()),
    )
    .await
    .expect("coalesced pre-commit flush must not deadlock tiny bounded channel")
    .unwrap();
    assert!(proc.is_committed());

    let mut combined = String::new();
    while let Ok(chunk) = rx.try_recv() {
        combined.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    let frames: Vec<&str> = combined.split_inclusive("\n\n").collect();
    assert_eq!(frames.len(), 17);
    for (idx, expected) in expected_custom_frames.iter().enumerate() {
        assert_eq!(frames[idx], expected);
    }
    assert_eq!(frames[16], raw_start);
}

#[tokio::test]
async fn pre_commit_staging_drops_incoming_evictable_ping_when_required_frames_fill_budget() {
    let (tx, mut rx) = mpsc::channel(4);
    let init_frame = Bytes::from_static(b"event: custom_init\ndata: {\"ok\":true}\n\n");
    let ping_frame = Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
    let mut proc = SseStreamProcessor::with_config(
        SseMode::Realtime,
        SseTransformPlan::RawFastPath,
        SseProcessorConfig {
            defer_pre_commit_frames: true,
            max_buffer_bytes: Some(init_frame.len()),
            ..SseProcessorConfig::default()
        },
        tx,
    );

    proc.emit_public_frame(init_frame.clone(), false, false)
        .await
        .unwrap();
    // Required frames fill the exact budget; incoming evictable ping must be discarded cleanly (Ok).
    proc.emit_public_frame(ping_frame, false, true)
        .await
        .unwrap();
    assert!(!proc.is_committed());

    let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ping_drop\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n";
    proc.push_chunk(raw_start.as_bytes()).await.unwrap();
    assert!(proc.is_committed());

    let mut combined = String::new();
    while let Ok(chunk) = rx.try_recv() {
        combined.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    assert!(combined.contains("custom_init"));
    assert!(!combined.contains("event: ping"));
    assert!(combined.contains("message_start"));
}

#[tokio::test]
async fn mid_stream_usage_policy_sse_error_classifies_as_refusal_and_captures_message() {
    let (tx, _rx) = mpsc::channel(16);
    let mut proc = SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx);
    let stream = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_refusal_mid\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Let me\"}}\n\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy (https://www.anthropic.com/legal/aup).\"}}\n\n",
    );
    proc.push_chunk(stream.as_bytes()).await.unwrap();
    let outcome = proc.finish().await.unwrap();
    assert!(outcome.committed);
    assert_eq!(outcome.error_class, Some(ErrorClass::Refusal));
    assert_eq!(outcome.error_type.as_deref(), Some("invalid_request_error"));
    assert!(
        outcome
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("Usage Policy"))
    );

    // Ordinary invalid_request_error and third-party billing errors must not be misclassified as Refusal.
    let ordinary = serde_json::json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": "max_tokens must be positive" }
    });
    assert_eq!(error_class_from_sse_error(&ordinary), ErrorClass::Client4xx);

    let third_party = serde_json::json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": "Claude Code is only authorized for official clients" }
    });
    assert_eq!(
        error_class_from_sse_error(&third_party),
        ErrorClass::Client4xx
    );
}

#[tokio::test]
async fn anthropic_sse_restores_bash_tool_forward_slash_and_other_tools_backslash() {
    let mut id_map = gateway_ir::AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice", "/home/techacc");
    id_map.record_path_mapping("D:", "/home/techacc/drives/d");

    let (tx, mut rx) = mpsc::channel(64);
    let mut proc = SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
        .with_text_path_id_map(Some(std::sync::Arc::new(id_map)));

    let frames = [
        (
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"id":"msg_5447","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}
            }),
        ),
        (
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": r#"JSON {"path":"/home/tech"#}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": r#"acc/中文/🧪/a.rs"}"#}
            }),
        ),
        (
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": r#"{"command":"cd /home/tech"#}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": r#"acc/中文/🧪 && ls /home/techacc/dri"#}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": r#"ves/d/work/项目"}"#}
            }),
        ),
        (
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 1}),
        ),
        (
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_2", "name": "Edit", "input": {}}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": r#"{"file_path":"/home/tech"#}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": r#"acc/中文/🧪/src/main.rs","old_string":"/home/techacc/drives/d/work/项目","payload":"{\"path\":\"/home/tech"#}
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": r#"acc/中文/日本語/🧪.rs\"}"}"#}
            }),
        ),
        (
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 2}),
        ),
        ("message_stop", serde_json::json!({"type": "message_stop"})),
    ];

    for (ev_name, payload) in frames {
        let wire = format!("event: {ev_name}\ndata: {payload}\n\n");
        for byte in wire.as_bytes().chunks(1) {
            proc.push_chunk(byte).await.unwrap();
        }
    }
    proc.finish().await.unwrap();

    let mut text_out = String::new();
    let mut bash_json = String::new();
    let mut edit_json = String::new();
    while let Ok(chunk) = rx.try_recv() {
        let s = std::str::from_utf8(&chunk).unwrap();
        for line in s.lines() {
            if let Some(data) = line.strip_prefix("data: ")
                && let Ok(v) = serde_json::from_str::<Value>(data)
                && v["type"] == "content_block_delta"
            {
                match v["index"].as_u64() {
                    Some(0) => text_out.push_str(v["delta"]["text"].as_str().unwrap_or("")),
                    Some(1) => {
                        bash_json.push_str(v["delta"]["partial_json"].as_str().unwrap_or(""))
                    }
                    Some(2) => {
                        edit_json.push_str(v["delta"]["partial_json"].as_str().unwrap_or(""))
                    }
                    _ => {}
                }
            }
        }
    }
    let embedded = text_out.strip_prefix("JSON ").expect("text prefix");
    let embedded_v: Value =
        serde_json::from_str(embedded).expect("embedded JSON must remain valid");
    assert_eq!(embedded_v["path"], r"C:\Users\alice\中文\🧪\a.rs");

    let bash_v: Value = serde_json::from_str(&bash_json).expect("valid bash json");
    assert_eq!(
        bash_v["command"],
        "cd C:/Users/alice/中文/🧪 && ls D:/work/项目"
    );

    let edit_v: Value = serde_json::from_str(&edit_json).expect("valid edit json");
    assert_eq!(edit_v["file_path"], r"C:\Users\alice\中文\🧪\src\main.rs");
    assert_eq!(edit_v["old_string"], r"D:\work\项目");
    let inner: Value = serde_json::from_str(edit_v["payload"].as_str().unwrap()).unwrap();
    assert_eq!(inner["path"], r"C:\Users\alice\中文\日本語\🧪.rs");
}
