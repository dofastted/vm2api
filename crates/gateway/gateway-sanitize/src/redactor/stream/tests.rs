use super::super::{LiteralRedactionRule, NativeRedactor, PlaceholderStyle, RedactorConfig};
use super::*;

#[test]
fn numbered_and_request_scoped_placeholders_survive_replay_and_every_split() {
    let nonce = 0x0123456789abcdef0123456789abcdef;
    let label = "CUSTOM_LONG_LABEL_123456";
    for (style, numbered, scoped) in [
        (
            PlaceholderStyle::KinDoubleBracket,
            "[[KIN_REDACT_0001]]",
            "[[KIN_REDACT_0001_0123456789ABCDEF0123456789ABCDEF]]",
        ),
        (
            PlaceholderStyle::BracketLabeled,
            "[REDACTED_CUSTOM_LONG_LABEL_123456_1]",
            "[REDACTED_CUSTOM_LONG_LABEL_123456_1_0123456789ABCDEF0123456789ABCDEF]",
        ),
    ] {
        let engine = NativeRedactor::new(RedactorConfig {
            placeholder_style: style,
            words: vec!["REDACT".into()],
            literal_rules: vec![LiteralRedactionRule {
                label: label.into(),
                secret: "test-value".into(),
            }],
            ..Default::default()
        });
        for (redactor, expected) in [
            (engine.clone(), numbered),
            (engine.with_request_nonce(nonce), scoped),
        ] {
            let mut input = serde_json::json!(["test-value", numbered, scoped]);
            let mut ids = AttemptIdMap::new();
            redactor.redact_json_value(&mut input, &mut ids).unwrap();
            assert_eq!(input, serde_json::json!([expected, numbered, scoped]));
            assert!(!is_incomplete_placeholder_prefix(expected));
            for split in 1..expected.len() {
                let (start, end) = expected.split_at(split);
                assert!(is_incomplete_placeholder_prefix(start), "{start}");
                let mut restorer = SseRedactionRestorer::new();
                assert!(restorer.push_chunk(start, &ids).is_empty());
                assert_eq!(restorer.push_chunk(end, &ids), "test-value");
            }
        }
    }
}

#[test]
fn sse_redaction_restorer_reassembles_1_byte_and_mid_placeholder_chunk_splits() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_redaction("[[KIN_REDACT_0001]]", "sk-live-secret-xyz");
    id_map.record_redaction(
        "[REDACTED_APIKEY_2]",
        "ghp_0123456789abcdef0123456789abcdef",
    );
    // Overlapping prefix placeholders (verifies longest-first sort in `unmask_redacted_text`!)
    id_map.record_redaction("TOK_1", "short_one");
    id_map.record_redaction("TOK_10", "longer_ten");
    // Slot-mapped Git SHA + virtual path (verifies 1-byte split restoration!)
    id_map.record_git_sha(
        "39004c578abcdef0123456789abcdef012345678",
        "deadbeef0123456789abcdef0123456789abcdef",
    );
    id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");

    assert_eq!(
        id_map.unmask_redacted_text("pair=TOK_10/TOK_1"),
        "pair=longer_ten/short_one"
    );

    let wire = "Keys: [[KIN_REDACT_0001]] and arr[0] plus [REDACTED_APIKEY_2] at /home/slot/workspace@deadbeef0123456789abcdef0123456789abcdef!";

    // Split every single byte (worst-case SSE fragmentation)
    let mut restorer = SseRedactionRestorer::new();
    let mut assembled = String::new();
    for ch in wire.chars() {
        let s = ch.to_string();
        assembled.push_str(&restorer.push_chunk(&s, &id_map));
    }
    assembled.push_str(&restorer.flush(&id_map));

    assert_eq!(
        assembled,
        "Keys: sk-live-secret-xyz and arr[0] plus ghp_0123456789abcdef0123456789abcdef at /Users/alice/project@39004c578abcdef0123456789abcdef012345678!"
    );

    // Regression (#41 P1-3): when BOTH 12-char short SHA AND 40-char full SHA are registered,
    // a 24-byte SSE split stopping at 16 hex digits MUST NOT prematurely replace the 12-char prefix!
    let mut sha_map = AttemptIdMap::new();
    sha_map.record_git_sha(
        "1111111111112222222222223333333333334444",
        "9d7ce23dd00ef4940cfba4978ed6137216cc8529",
    );
    sha_map.record_git_sha("111111111111", "9d7ce23dd00e");
    let mut sha_restorer = SseRedactionRestorer::new();
    let mut sha_out = String::new();
    sha_out.push_str(&sha_restorer.push_chunk("commit 9d7ce23dd00ef494", &sha_map));
    sha_out.push_str(&sha_restorer.push_chunk("0cfba4978ed6137216cc8529 ok", &sha_map));
    sha_out.push_str(&sha_restorer.flush(&sha_map));
    assert_eq!(
        sha_out,
        "commit 1111111111112222222222223333333333334444 ok"
    );
}

#[test]
fn sse_restorer_emits_text_tail_before_tool_start() {
    use gateway_ir::{FlatStopReason, FlatStreamEvent::*};

    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");
    let mut restorer = SseRedactionRestorer::new();
    let mut flushed = Vec::new();
    let mut text = TextDelta {
        index: 0,
        text: "Updated /home/slot/workspace.".into(),
        phase: Some("commentary".into()),
    };
    restorer.restore_stream_event(&mut text, &id_map, &mut flushed);
    assert!(matches!(text, TextDelta { text, .. } if text == "Updated "));
    assert!(flushed.is_empty());

    let mut tool = ToolCallStart {
        index: 1,
        call_id: "call_1".into(),
        name: "Write".into(),
        signature: None,
        is_custom: false,
        namespace: None,
    };
    restorer.restore_stream_event(&mut tool, &id_map, &mut flushed);
    assert_eq!(
        flushed,
        [TextDelta {
            index: 0,
            text: "/Users/alice/project.".into(),
            phase: Some("commentary".into()),
        }]
    );
    flushed.clear();

    for mut event in [
        ToolCallEnd {
            index: 1,
            call_id: Some("call_1".into()),
        },
        Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ] {
        restorer.restore_stream_event(&mut event, &id_map, &mut flushed);
        assert!(flushed.is_empty());
    }
    restorer.flush_remaining(&id_map, &mut flushed);
    assert!(flushed.is_empty());
}

#[test]
fn sse_restorer_flushes_content_at_block_boundaries() {
    use gateway_ir::{FlatMedia, FlatStreamEvent::*, MediaKind, MediaSource, SealedBlob};

    let mut id_map = AttemptIdMap::new();
    id_map.record_redaction("[[KIN_REDACT_0001]]", "restored");
    for mut boundary in [
        TextDelta {
            index: 1,
            text: "REDACT_0001]]".into(),
            phase: None,
        },
        ThinkingStart {
            index: 0,
            item_id: None,
        },
        SealedThinking {
            index: 1,
            sealed: SealedBlob::AnthropicRedactedThinking {
                data: "sealed".into(),
                origin_account_id: None,
            },
        },
        SearchResult {
            index: 1,
            query: None,
            payload: serde_json::json!([]),
        },
        MediaOutput {
            index: 1,
            media: FlatMedia {
                kind: MediaKind::Image,
                media_type: "image/png".into(),
                source: MediaSource::Base64 { data: "".into() },
                detail: None,
                filename: None,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
                media_options: None,
            },
        },
    ] {
        let mut restorer = SseRedactionRestorer::new();
        let tail = TextDelta {
            index: 0,
            text: "[[KIN_".into(),
            phase: None,
        };
        let mut chunk = tail.clone();
        let mut flushed = Vec::new();
        restorer.restore_stream_event(&mut chunk, &id_map, &mut flushed);
        assert!(matches!(chunk, TextDelta { text, .. } if text.is_empty()));
        assert!(flushed.is_empty());
        restorer.restore_stream_event(&mut boundary, &id_map, &mut flushed);
        assert_eq!(flushed, [tail], "before {boundary:?}");
    }
}

#[test]
fn sse_restorer_keeps_same_block_chunks_and_independent_tool_args() {
    use gateway_ir::{FlatStreamEvent::*, VendorProto, VendorSignature};

    let mut id_map = AttemptIdMap::new();
    id_map.record_redaction("[[KIN_REDACT_0001]]", "restored");
    id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");
    let mut restorer = SseRedactionRestorer::new();
    let mut step = |mut event| {
        let mut flushed = Vec::new();
        restorer.restore_stream_event(&mut event, &id_map, &mut flushed);
        (event, flushed)
    };
    let text = |text: &str| TextDelta {
        index: 1,
        text: text.into(),
        phase: None,
    };
    let thinking = |text: &str| ThinkingDelta {
        index: 1,
        text: text.into(),
    };
    let args = |partial_json: &str| ToolCallArgsDelta {
        index: 0,
        call_id: Some("call_0".into()),
        partial_json: partial_json.into(),
    };
    let sig = || VendorSignature::new(VendorProto::Anthropic, None, "signature");
    let text_signature = |index| TextSignature {
        index,
        signature: sig(),
    };
    let thinking_signature = |index| ThinkingSignature {
        index,
        signature: sig(),
    };

    assert_eq!(
        step(args(r#"{"path":"/home/slot/work"#)),
        (args(r#"{"path":""#), vec![])
    );
    assert_eq!(step(text("[[KIN_")), (text(""), vec![]));
    assert!(
        step(TextCitation {
            index: 1,
            citation: serde_json::json!({})
        })
        .1
        .is_empty()
    );
    assert!(step(text_signature(2)).1.is_empty());
    assert_eq!(
        step(text("REDACT_0001]] at /home/slot/work")),
        (text("restored at "), vec![])
    );
    assert_eq!(step(text("space.")), (text(""), vec![]));
    assert_eq!(step(text_signature(1)).1, [text("/Users/alice/project.")]);

    assert_eq!(step(thinking("[[KIN_")), (thinking(""), vec![]));
    assert!(
        step(ThinkingStart {
            index: 1,
            item_id: None
        })
        .1
        .is_empty()
    );
    assert!(step(thinking_signature(2)).1.is_empty());
    assert_eq!(
        step(thinking("REDACT_0001]] at /home/slot/workspace.")),
        (thinking("restored at "), vec![])
    );
    assert_eq!(
        step(thinking_signature(1)).1,
        [thinking("/Users/alice/project.")]
    );
    assert_eq!(
        step(thinking("/home/slot/workspace.")),
        (thinking(""), vec![])
    );
    assert_eq!(
        step(text("Done")),
        (text("Done"), vec![thinking("/Users/alice/project.")])
    );
    assert_eq!(
        step(args(r#"space"}"#)),
        (args(r#"/Users/alice/project"}"#), vec![])
    );
}

#[test]
fn sse_restorer_holds_exact_virtual_path_across_chunk_boundary_for_suffix_and_fallback() {
    // Both `/home/slot/app` -> `/Users/alice/my-app` and `/home/slot` -> `/Users/alice`
    let mut with_parent = AttemptIdMap::new();
    with_parent.record_path_mapping("/Users/alice/my-app", "/home/slot/app");
    with_parent.record_path_mapping("/Users/alice", "/home/slot");

    // 1. Chunk split right at `/home/slot/app` + `le/x`: holds exact prefix, then rejects
    //    `/home/slot/app` and falls back to `/home/slot` -> `/Users/alice/apple/x`.
    let mut r = SseRedactionRestorer::new();
    let mut out = String::new();
    let c1 = r.push_chunk("Check /home/slot/app", &with_parent);
    assert_eq!(c1, "Check ");
    out.push_str(&c1);
    out.push_str(&r.push_chunk("le/x", &with_parent));
    out.push_str(&r.flush(&with_parent));
    assert_eq!(out, "Check /Users/alice/apple/x");

    // 2. Without `/home/slot` fallback, `/home/slot/app` + `le/x` stays intact verbatim.
    let mut without_parent = AttemptIdMap::new();
    without_parent.record_path_mapping("/Users/alice/my-app", "/home/slot/app");
    let mut r2 = SseRedactionRestorer::new();
    let mut out2 = String::new();
    out2.push_str(&r2.push_chunk("Check /home/slot/app", &without_parent));
    out2.push_str(&r2.push_chunk("le/x", &without_parent));
    out2.push_str(&r2.flush(&without_parent));
    assert_eq!(out2, "Check /home/slot/apple/x");

    // 3. `/home/slot/app` + `/x` restores cleanly.
    let mut r3 = SseRedactionRestorer::new();
    let mut out3 = String::new();
    out3.push_str(&r3.push_chunk("/home/slot/app", &with_parent));
    out3.push_str(&r3.push_chunk("/x", &with_parent));
    out3.push_str(&r3.flush(&with_parent));
    assert_eq!(out3, "/Users/alice/my-app/x");

    // 4. `/home/slot/app` + EOF restores on flush.
    let mut r4 = SseRedactionRestorer::new();
    let mut out4 = String::new();
    assert_eq!(r4.push_chunk("/home/slot/app", &with_parent), "");
    out4.push_str(&r4.flush(&with_parent));
    assert_eq!(out4, "/Users/alice/my-app");

    // 5. `/home/slot/app` + `.` + EOF restores prose period cleanly, whereas
    //    `/home/slot/app` + `.` + `bak` rejects `/home/slot/app` and falls back to `/home/slot`.
    let mut r5 = SseRedactionRestorer::new();
    let mut out5 = String::new();
    out5.push_str(&r5.push_chunk("updated /home/slot/app", &with_parent));
    out5.push_str(&r5.push_chunk(".", &with_parent));
    out5.push_str(&r5.flush(&with_parent));
    assert_eq!(out5, "updated /Users/alice/my-app.");

    let mut r6 = SseRedactionRestorer::new();
    let mut out6 = String::new();
    out6.push_str(&r6.push_chunk("updated /home/slot/app", &with_parent));
    out6.push_str(&r6.push_chunk(".", &with_parent));
    out6.push_str(&r6.push_chunk("bak", &with_parent));
    out6.push_str(&r6.flush(&with_parent));
    assert_eq!(out6, "updated /Users/alice/app.bak");

    // 6. 1-byte SSE fragmentation of prose punctuation + sibling extensions + fallback.
    let wire = "See /home/slot/app. Also /home/slot/apple/x, /home/slot/app.bak, <cwd>/home/slot/app</cwd>, **/home/slot/app**";
    let mut r7 = SseRedactionRestorer::new();
    let mut out7 = String::new();
    for ch in wire.chars() {
        out7.push_str(&r7.push_chunk(&ch.to_string(), &with_parent));
    }
    out7.push_str(&r7.flush(&with_parent));
    assert_eq!(
        out7,
        "See /Users/alice/my-app. Also /Users/alice/apple/x, /Users/alice/app.bak, <cwd>/Users/alice/my-app</cwd>, **/Users/alice/my-app**"
    );
}

#[test]
fn nested_json_paths_in_fragmented_tool_arguments() {
    let mut map = AttemptIdMap::new();
    map.record_path_mapping(r"D:\中文", "/home/slot");
    let inner = serde_json::json!(["/home/slot/日本語/🧪.rs"]).to_string();
    let middle = serde_json::json!({"inner": inner}).to_string();
    let input = serde_json::json!({"payload": middle, "plain": "{not json} /home/slot/a"});
    let mut stream = SseRedactionRestorer::new();
    let mut out = String::new();
    let mut flushed = Vec::new();
    for ch in input.to_string().chars() {
        let mut event = FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: None,
            partial_json: ch.to_string(),
        };
        stream.restore_stream_event(&mut event, &map, &mut flushed);
        let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = event else {
            panic!("expected tool arguments");
        };
        out.push_str(&partial_json);
    }
    assert!(flushed.is_empty());
    let outer: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(outer["plain"], r"{not json} D:\中文\a");
    let middle: serde_json::Value =
        serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
    let inner: serde_json::Value = serde_json::from_str(middle["inner"].as_str().unwrap()).unwrap();
    assert_eq!(inner[0], r"D:\中文\日本語\🧪.rs");
}

#[test]
fn sse_redactor_streams_large_incomplete_json_prefix_with_bounded_hold() {
    const MAX_UNEMITTED_BYTES: usize = 16 * 1024;

    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let input = format!(r#"{{"text":"{}"#, "x".repeat(200 * 1024));
    let mut restorer = SseRedactionRestorer::new();
    let mut received = 0;
    let mut emitted = 0;
    let mut assembled = String::new();

    for chunk in input.as_bytes().chunks(4096) {
        let chunk = std::str::from_utf8(chunk).expect("test chunks stay UTF-8");
        received += chunk.len();
        let piece = restorer.push_chunk(chunk, &id_map);
        emitted += piece.len();
        assembled.push_str(&piece);
        assert!(
            received.saturating_sub(emitted) <= MAX_UNEMITTED_BYTES,
            "held {} bytes after delta, limit {MAX_UNEMITTED_BYTES}",
            received.saturating_sub(emitted)
        );
    }

    assembled.push_str(&restorer.flush(&id_map));
    assert_eq!(assembled, input);
}

#[test]
fn sse_redactor_preserves_order_across_long_json_candidates() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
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
        let mut restorer = SseRedactionRestorer::new();
        let mut output = restorer.push_chunk(input, &id_map);
        output.push_str(&restorer.flush(&id_map));
        assert_eq!(output, expected, "input {input:?}");
    }
}

#[test]
fn sse_redactor_bounds_long_number_arrays_and_whitespace() {
    const MAX_UNEMITTED_BYTES: usize = 16 * 1024;

    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let mut numbers = String::from("values [");
    for index in 0..40_000 {
        if index > 0 {
            numbers.push_str(", ");
        }
        numbers.push_str(&index.to_string());
    }
    numbers.push_str("] end");
    let whitespace = format!("object {{{}\"a\": 1}} end", " ".repeat(200 * 1024));

    for input in [numbers, whitespace] {
        let mut restorer = SseRedactionRestorer::new();
        let mut received = 0;
        let mut emitted = 0;
        let mut assembled = String::new();
        for chunk in input.as_bytes().chunks(4096) {
            let chunk = std::str::from_utf8(chunk).expect("test chunks stay UTF-8");
            received += chunk.len();
            let piece = restorer.push_chunk(chunk, &id_map);
            emitted += piece.len();
            assembled.push_str(&piece);
            assert!(
                received.saturating_sub(emitted) <= MAX_UNEMITTED_BYTES,
                "held {} bytes after delta, limit {MAX_UNEMITTED_BYTES}",
                received.saturating_sub(emitted)
            );
        }
        assembled.push_str(&restorer.flush(&id_map));
        assert_eq!(assembled, input);
    }
}

#[test]
fn sse_redactor_without_mapping_passes_each_delta_immediately() {
    let id_map = AttemptIdMap::default();
    let mut restorer = SseRedactionRestorer::new();
    for chunk in [r#"{"path":"/tmp/part"#, r#"ial"}"#, " tail"] {
        assert_eq!(restorer.push_chunk(chunk, &id_map), chunk);
    }
    assert!(restorer.flush(&id_map).is_empty());
}

#[test]
fn stop_safeguard_results_tool_ids_restore_for_client() {
    // #4423: Auto-mode approvals carry upstream-rewritten tool_use_ids;
    // the terminal Stop must restore them to client ids before the client
    // encoder renders the message_delta.
    let mut id_map = gateway_ir::AttemptIdMap::default();
    id_map.record_tool_id("toolu_CLIENT_1", "toolu_UPSTREAM_1");
    let mut restorer = SseRedactionRestorer::new();
    let mut flushed = Vec::new();
    let mut ev = gateway_ir::FlatStreamEvent::Stop {
        reason: gateway_ir::FlatStopReason::ToolUse,
        stop_sequence: None,
        safeguard_results: Some(serde_json::json!([
            {
                "tool_use_ids": ["toolu_UPSTREAM_1"],
                "status": { "tool_uses": { "toolu_UPSTREAM_1": { "verdict": "approved" } } }
            }
        ])),
    };
    restorer.restore_stream_event(&mut ev, &id_map, &mut flushed);
    match ev {
        gateway_ir::FlatStreamEvent::Stop {
            safeguard_results: Some(sg),
            ..
        } => {
            assert_eq!(sg[0]["tool_use_ids"][0], "toolu_CLIENT_1");
            assert!(sg[0]["status"]["tool_uses"]["toolu_CLIENT_1"].is_object());
            assert!(
                sg[0]["status"]["tool_uses"]
                    .get("toolu_UPSTREAM_1")
                    .is_none()
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }
}
