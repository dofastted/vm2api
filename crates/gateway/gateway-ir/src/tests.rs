use crate::*;
use compact_str::CompactString;
use serde_json::json;
use std::borrow::Cow;
use std::sync::Arc;

#[test]
fn routing_facts_truncates_tail_text_to_8kb_on_utf8_boundary() {
    // Each '中' is 3 UTF-8 bytes; 3000 chars = 9000 bytes > 8192 bytes.
    let raw = "中".repeat(3000);
    let facts =
        RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-4-6", true).with_tail_text(&raw);

    assert!(facts.tail_text_8kb.len() <= MAX_TAIL_TEXT_BYTES);
    // 8192 / 3 = 2730 chars = 8190 bytes (must not split a 3-byte codepoint).
    assert_eq!(facts.tail_text_8kb.len(), 8190);
    assert!(facts.tail_text_8kb.chars().all(|c| c == '中'));
}

#[test]
fn response_path_restore_only_json_escapes_complete_values_and_arrays() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");

    let response = concat!(
        r#"ordinary /home/techacc/中文/项目/main.py | "#,
        r#"object {"path":"/home/techacc/中文/项目/main.py","/home/techacc/中文/key":"/home/techacc/中文/value"} | "#,
        r#"array ["/home/techacc/中文/项目/a.py","/home/techacc/中文/项目/b.py"] | "#,
        r#"nested {"paths":[{"path":"/home/techacc/中文/nested.py"}]} | "#,
        r#"top ["/home/techacc/中文/top.py"] | "#,
        "```json\n{\"path\":\"/home/techacc/中文/code.py\"}\n``` | ",
        r#"```text
cat C:\Users\alice\中文\run.sh
log path C:\Users\alice\中文\service.log
``` | "#,
        r#"broken {a: "b /home/techacc/中文/broken.py"#,
    );
    let expected = concat!(
        r#"ordinary C:\Users\alice\中文\项目\main.py | "#,
        r#"object {"path":"C:\\Users\\alice\\中文\\项目\\main.py","C:\\Users\\alice\\中文\\key":"C:\\Users\\alice\\中文\\value"} | "#,
        r#"array ["C:\\Users\\alice\\中文\\项目\\a.py","C:\\Users\\alice\\中文\\项目\\b.py"] | "#,
        r#"nested {"paths":[{"path":"C:\\Users\\alice\\中文\\nested.py"}]} | "#,
        r#"top ["C:\\Users\\alice\\中文\\top.py"] | "#,
        "```json\n{\"path\":\"C:\\\\Users\\\\alice\\\\中文\\\\code.py\"}\n``` | ",
        r#"```text
cat C:\Users\alice\中文\run.sh
log path C:\Users\alice\中文\service.log
``` | "#,
        r#"broken {a: "b C:\Users\alice\中文\broken.py"#,
    );

    let restored = id_map
        .restore_mapped_text_cow_for_response(response)
        .into_owned();
    assert_eq!(restored, expected);
    let fenced_json = restored
        .split_once("```json\n")
        .and_then(|(_, rest)| rest.split_once("\n```").map(|(json, _)| json))
        .expect("fenced JSON fixture");
    let parsed: serde_json::Value = serde_json::from_str(fenced_json).expect("valid fenced JSON");
    assert_eq!(parsed["path"], r#"C:\Users\alice\中文\code.py"#);
}

#[test]
fn nested_json_paths_round_trip_at_every_split() {
    let mut map = AttemptIdMap::new();
    map.record_path_mapping(r"C:\Users\用户", "/home/slot");
    let mut input = r"/home/slot/中文\日本語/🧪/main.rs".to_owned();
    let path = r"C:\Users\用户\中文\日本語\🧪\main.rs";
    let mut expected = path.to_owned();
    for depth in 0..=3 {
        let actual = map.restore_mapped_text_cow_for_response(&input);
        assert_eq!(actual, expected, "depth {depth}");
        if depth > 0 {
            assert_eq!(map.restore_virtual_paths_in_json(&input), expected);
            let mut value = actual.into_owned();
            for _ in 0..depth {
                let parsed: serde_json::Value = serde_json::from_str(&value).unwrap();
                value = parsed["payload"][0].as_str().unwrap().to_owned();
            }
            assert_eq!(value, path);
        }
        for tool in [false, true] {
            if tool && depth == 0 {
                continue;
            }
            for split in input.char_indices().map(|(i, _)| i).chain([input.len()]) {
                let mut stream = StreamingPathAndShaRestorer::new();
                let mut out = stream.push(&input[..split], &map, tool);
                out.push_str(&stream.push(&input[split..], &map, tool));
                out.push_str(&stream.flush(&map, tool));
                assert_eq!(out, expected, "depth {depth}, tool {tool}, split {split}");
            }
        }
        let wrap = |payload: &str, root: &str| {
            json!({
                "payload": [payload, format!("{root}\nnext"), format!("{root}\"end")],
                "ordinary": format!("{{not json}} {root} [not {root}]"),
                "sibling": root
            })
            .to_string()
        };
        input = wrap(&input, "/home/slot/a");
        expected = wrap(&expected, r"C:\Users\用户\a");
    }
}

#[test]
fn nested_json_paths_keep_prose_and_sibling_boundaries() {
    let mut map = AttemptIdMap::new();
    map.record_path_mapping(r"C:\Users\用户", "/home/slot");
    let payload = |path: &str| {
        let object = json!({(path): path}).to_string();
        let array = format!("[1, true,\n{}]", json!([path]));
        json!({
            "text": format!("{path} {object} {{not json: {path}}} {array} {path}"),
            "other": format!("{{\"bad\": nope {path}}} \"{path}\""),
        })
        .to_string()
    };
    let input = payload("/home/slot/日本語/🧪");
    let escaped = r#"{"payload":"\u007b\u0022p\u0022: \u0022/home/slot/日本語/🧪\u0022\u007d"}"#;
    let mut streamed = StreamingPathAndShaRestorer::new();
    let mut restored = String::new();
    for ch in escaped.chars() {
        restored.push_str(&streamed.push(&ch.to_string(), &map, true));
    }
    restored.push_str(&streamed.flush(&map, true));
    assert_eq!(restored, map.restore_virtual_paths_in_json(escaped));
    let outer: serde_json::Value = serde_json::from_str(&restored).unwrap();
    let inner: serde_json::Value =
        serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
    assert_eq!(inner["p"], r"C:\Users\用户\日本語\🧪");
    for (forward, expected) in [
        (false, r"C:\Users\用户\日本語\🧪"),
        (true, "C:/Users/用户/日本語/🧪"),
    ] {
        let mut stream = StreamingPathAndShaRestorer::new();
        let mut out = String::new();
        for ch in input.chars() {
            out.push_str(&stream.push_with_win_forward_slash(&ch.to_string(), &map, true, forward));
        }
        out.push_str(&stream.flush_with_win_forward_slash(&map, true, forward));
        assert_eq!(out, payload(expected));
    }
    map.mark_virtual_path_forward_slash("/home/slot");
    assert_eq!(
        map.restore_virtual_paths_in_json(&input),
        payload("C:/Users/用户/日本語/🧪")
    );
}

#[test]
fn response_path_streams_large_incomplete_json_prefix_with_bounded_hold() {
    const MAX_UNEMITTED_BYTES: usize = 16 * 1024;

    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let input = format!(r#"{{"text":"{}"#, "x".repeat(200 * 1024));
    let mut restorer = ResponseTextPathRestorer::new();
    let mut received = 0;
    let mut emitted = 0;
    let mut assembled = String::new();

    for chunk in input.as_bytes().chunks(4096) {
        let chunk = std::str::from_utf8(chunk).expect("test chunks stay UTF-8");
        received += chunk.len();
        let piece = restorer.push(chunk, &id_map);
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
fn response_path_scanner_processes_each_byte_once_when_input_doubles() {
    fn measure(input: &str) -> (usize, usize) {
        let mut id_map = AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
        let mut restorer = ResponseTextPathRestorer::new();
        for chunk in input.as_bytes().chunks(257) {
            let chunk = std::str::from_utf8(chunk).expect("test chunks stay UTF-8");
            restorer.push(chunk, &id_map);
        }
        restorer.flush(&id_map);
        (input.len(), restorer.processed_bytes())
    }

    let once = format!(r#"{{"text":"{}"#, "x".repeat(50 * 1024));
    let twice = format!("{once}{once}");
    let (once_len, once_processed) = measure(&once);
    let (twice_len, twice_processed) = measure(&twice);

    assert_eq!(once_processed, once_len);
    assert_eq!(twice_processed, twice_len);
    assert_eq!(twice_processed, once_processed * 2);
}

#[test]
fn response_path_stream_without_mapping_passes_each_delta_immediately() {
    let id_map = AttemptIdMap::default();
    let mut restorer = ResponseTextPathRestorer::new();
    for chunk in [r#"{"path":"/tmp/part"#, r#"ial"}"#, " tail"] {
        assert_eq!(restorer.push(chunk, &id_map), chunk);
    }
    assert!(restorer.flush(&id_map).is_empty());
}

#[test]
fn response_path_stream_matches_non_streaming_for_truncated_json_prefix() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let input = r#"{"path":"/home/techacc/中文/项目""#;
    let non_streaming = id_map
        .restore_mapped_text_cow_for_response(input)
        .into_owned();

    let mut restorer = ResponseTextPathRestorer::new();
    let mut streaming = String::new();
    for chunk in input.chars().map(|ch| ch.to_string()) {
        streaming.push_str(&restorer.push(&chunk, &id_map));
    }
    streaming.push_str(&restorer.flush(&id_map));

    assert_eq!(streaming, non_streaming);
    assert_eq!(streaming, r#"{"path":"C:\\Users\\alice\\中文\\项目""#);
}

#[test]
fn slot_context_c1_raw_fast_path_requires_every_single_gate() {
    let mut facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-4-6", true);
    let mut base_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    base_ctx.official_passthrough = true;
    assert!(base_ctx.allows_raw_fast_path(&facts));

    // Single-violation counterexamples (Code Standards §2 Rule 15 & C1):
    let mut retry_ctx = base_ctx.clone();
    retry_ctx.attempt = 2;
    assert!(!retry_ctx.allows_raw_fast_path(&facts));

    let mut switched_ctx = base_ctx.clone();
    switched_ctx.slot_switched = true;
    assert!(!switched_ctx.allows_raw_fast_path(&facts));

    let mut redact_ctx = base_ctx.clone();
    redact_ctx.redaction_enabled = true;
    assert!(!redact_ctx.allows_raw_fast_path(&facts));

    let mut fixed_ctx = base_ctx.clone();
    fixed_ctx.fixed_official = true;
    assert!(!fixed_ctx.allows_raw_fast_path(&facts));

    let mut rewrite_ctx = base_ctx.clone();
    rewrite_ctx.slot_rewrite_required = true;
    assert!(!rewrite_ctx.allows_raw_fast_path(&facts));

    let mut sig_ctx = base_ctx.clone();
    sig_ctx.needs_signature_strip = true;
    assert!(!sig_ctx.allows_raw_fast_path(&facts));

    let mut beta_ctx = base_ctx.clone();
    beta_ctx
        .sticky_rejected_betas
        .push("advisor-2026".to_owned());
    assert!(!beta_ctx.allows_raw_fast_path(&facts));

    facts.has_remote_images = true;
    assert!(!base_ctx.allows_raw_fast_path(&facts));
}

#[test]
fn invariant_1_splits_leading_vs_mid_turn_directives_around_first_assistant() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gpt-5.2-codex",
        true,
    ));
    req.items = vec![
        FlatItem::user_text(0, "Turn 1 user prompt"),
        FlatItem::assistant_text(1, "Turn 1 assistant reply"),
        FlatItem::user_text(2, "Turn 2 follow-up"),
    ];
    req.directives = vec![
        // Mis-labeled mid-turn before first assistant -> normalized to Leading + CustomSystem
        SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::Developer,
            position: DirectivePos::AfterItem(0),
            wrapper: ReminderWrapper::Plain,
            text: "Early developer instruction".to_owned(),
            cache_control: None,
            turn_controls: None,
        },
        // Appears after first assistant -> stays AfterItem(1) and becomes MidTurnContext
        SystemDirective {
            origin: DirectiveOrigin::CustomSystem,
            role_hint: DirectiveRole::System,
            position: DirectivePos::AfterItem(1),
            wrapper: ReminderWrapper::Plain,
            text: "Mid-turn state injection".to_owned(),
            cache_control: Some(CacheControlMark::global_one_hour()),
            turn_controls: None,
        },
    ];

    req.after_parse();

    assert_eq!(req.directives[0].position, DirectivePos::Leading);
    assert_eq!(req.directives[0].origin, DirectiveOrigin::CustomSystem);

    assert_eq!(req.directives[1].position, DirectivePos::AfterItem(1));
    assert_eq!(req.directives[1].origin, DirectiveOrigin::MidTurnContext);
    // #3084: global scope stripped on mid-turn directive
    assert_eq!(
        req.directives[1]
            .cache_control
            .as_ref()
            .and_then(|c| c.scope.as_deref()),
        None
    );
}

#[test]
fn response_path_scanner_rejects_non_json_brackets_without_poisoning_later_paths() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let input = concat!(
        r#"broken {a: "b /home/techacc/中文/broken.py and /home/techacc/中文/after.py | "#,
        r#"extra ] before /home/techacc/中文/extra.py | "#,
        r#"link [x](https://example.com) then /home/techacc/中文/link.py"#,
    );
    let expected = concat!(
        r#"broken {a: "b C:\Users\alice\中文\broken.py and C:\Users\alice\中文\after.py | "#,
        r#"extra ] before C:\Users\alice\中文\extra.py | "#,
        r#"link [x](https://example.com) then C:\Users\alice\中文\link.py"#,
    );

    assert_eq!(
        id_map
            .restore_mapped_text_cow_for_response(input)
            .into_owned(),
        expected
    );
}

#[test]
fn response_path_stream_preserves_text_around_invalid_image_brackets_and_urls() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping("/Users/alice", "/home/techacc");
    id_map.record_tool_dir_mapping(".cursor", ".claude/ext/d1");
    let input = concat!(
        "f[Image: source: /private/tmp/claude-502/-Users-alice-Desktop-Cursor-demo/tasks/images/1.webp] ",
        "Remote URL: https://example.com/Users/alice/.cursor/foo"
    );
    let expected = concat!(
        "f[Image: source: /private/tmp/claude-502/-Users-alice-Desktop-Cursor-demo/tasks/images/1.webp] ",
        "Remote URL: https://example.com/Users/alice/.cursor/foo"
    );
    let mut restorer = ResponseTextPathRestorer::new();
    let mut restored = String::new();
    for chunk in input.chars().map(|ch| ch.to_string()) {
        restored.push_str(&restorer.push(&chunk, &id_map));
    }
    restored.push_str(&restorer.flush(&id_map));
    assert_eq!(restored, expected);
}

#[test]
fn response_path_stream_preserves_markdown_link_text_and_unicode_escape() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping("/Users/alice/Projects/demo", "/home/techacc/Projects/demo");
    let input = r#"[file.py](\u003c/home/techacc/Projects/demo/file.py\u003e)"#;
    let mut restorer = ResponseTextPathRestorer::new();
    let mut restored = String::new();
    for chunk in input.chars().map(|ch| ch.to_string()) {
        restored.push_str(&restorer.push(&chunk, &id_map));
    }
    restored.push_str(&restorer.flush(&id_map));
    assert_eq!(
        restored,
        r#"[file.py](\u003c/Users/alice/Projects/demo/file.py\u003e)"#
    );
}

#[test]
fn response_path_scanner_preserves_order_across_long_json_candidates() {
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
        let restored = id_map
            .restore_mapped_text_cow_for_response(input)
            .into_owned();
        assert_eq!(restored, expected, "input {input:?}");
    }
}

#[test]
fn response_path_scanner_bounds_long_number_arrays_and_whitespace() {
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
        let mut restorer = ResponseTextPathRestorer::new();
        let mut received = 0;
        let mut emitted = 0;
        let mut assembled = String::new();
        for chunk in input.as_bytes().chunks(4096) {
            let chunk = std::str::from_utf8(chunk).expect("test chunks stay UTF-8");
            received += chunk.len();
            let piece = restorer.push(chunk, &id_map);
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
fn response_path_scanner_has_identity_for_fixed_seed_texts_and_splits() {
    const TEMPLATES: [&str; 10] = [
        "values [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] end",
        "object {                                        \"a\": 1} end",
        r#"nested {"items":[{"name":"tmp"}],"ok":true}"#,
        r#"broken {a: "b /tmp/log.txt" and [1, 2, 3]"#,
        "```json\n{\"path\":\"/tmp/a\\\\b\"}\n```",
        "```text\ncat C:\\Users\\alice\\x\nlog /tmp/a\n```",
        "[link](https://example.com/a[b]) /tmp/file.txt",
        r#"中文 🧪 é，全角：；（） [ ] { } \"#,
        r#"prefix ["x", {"y": [1, 2, 3]}] suffix"#,
        "long                                                \"a\": 1",
    ];

    fn next_random(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state
    }

    fn restore_with_random_splits(input: &str, id_map: &AttemptIdMap, state: &mut u64) -> String {
        let chars: Vec<char> = input.chars().collect();
        let mut restorer = ResponseTextPathRestorer::new();
        let mut output = String::new();
        let mut offset = 0;
        while offset < chars.len() {
            let width = (next_random(state) as usize % 7) + 1;
            let end = (offset + width).min(chars.len());
            let chunk: String = chars[offset..end].iter().collect();
            output.push_str(&restorer.push(&chunk, id_map));
            offset = end;
        }
        output.push_str(&restorer.flush(id_map));
        output
    }

    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let mut state = 0x4d595df4d0f33173;
    for case in 0..10_000 {
        let first = TEMPLATES[next_random(&mut state) as usize % TEMPLATES.len()];
        let second = TEMPLATES[next_random(&mut state) as usize % TEMPLATES.len()];
        let input = format!("case {case} {first} {second}");
        assert!(!input.contains("/home/techacc/中文"));

        let full = id_map
            .restore_mapped_text_cow_for_response(&input)
            .into_owned();
        assert_eq!(full, input, "full case {case}");

        let mut one_byte = ResponseTextPathRestorer::new();
        let mut one_byte_out = String::new();
        for ch in input.chars() {
            let chunk = ch.to_string();
            one_byte_out.push_str(&one_byte.push(&chunk, &id_map));
        }
        one_byte_out.push_str(&one_byte.flush(&id_map));
        assert_eq!(one_byte_out, input, "one-char case {case}");

        let random_out = restore_with_random_splits(&input, &id_map, &mut state);
        assert_eq!(random_out, input, "random-split case {case}");
    }
}

#[test]
fn response_path_scanner_has_split_invariance_around_mapped_brackets() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
    let cases = [
        r#"before /home/techacc/中文/src["a"] after"#,
        r#"before /home/techacc/中文/src{"a":1} after"#,
        r#"before /home/techacc/中文/src[] after"#,
        r#"before /home/techacc/中文/src{} after"#,
        r#"before /home/techacc/中文/src"a" after"#,
        r#"before ["/home/techacc/中文/src"] after"#,
    ];

    for input in cases {
        let expected = id_map
            .restore_mapped_text_cow_for_response(input)
            .into_owned();
        for width in 1..=9 {
            let chars: Vec<char> = input.chars().collect();
            let mut restorer = ResponseTextPathRestorer::new();
            let mut output = String::new();
            let mut offset = 0;
            while offset < chars.len() {
                let end = (offset + width).min(chars.len());
                let chunk: String = chars[offset..end].iter().collect();
                output.push_str(&restorer.push(&chunk, &id_map));
                offset = end;
            }
            output.push_str(&restorer.flush(&id_map));
            assert_eq!(output, expected, "width {width}, input {input:?}");
        }
    }
}

#[test]
fn invariant_2_pairs_tools_fifo_merges_split_calls_coerces_gemini_and_repairs_orphans() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        false,
    ));

    req.items = vec![
        FlatItem::user_text(0, "Inspect files"),
        // Nameless call -> must be dropped along with its matching result
        FlatItem {
            turn_index: 99,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "bad_nameless".to_owned(),
                name: "   ".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        // Split assistant tool call #1 (missing ID + empty args_json)
        FlatItem {
            turn_index: 10,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: String::new(),
                name: "Read".to_owned(),
                args_json: String::new(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        // Split assistant tool call #2 (missing ID, unpaired -> must synthesize ToolResult)
        FlatItem {
            turn_index: 11,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: String::new(),
                name: "Bash".to_owned(),
                args_json: "{\"cmd\":\"ls\"}".to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        // Result for nameless call -> dropped
        FlatItem {
            turn_index: 12,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "bad_nameless".to_owned(),
                tool_name: None,
                output_text: "ignored".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        // Gemini mis-tagged `functionResponse` under `Assistant` with missing call_id -> coerced to `User` & FIFO paired to `Read`
        FlatItem {
            turn_index: 13,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolResult {
                call_id: String::new(),
                tool_name: Some("Read".to_owned()),
                output_text: "file contents".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        // Orphan ToolResult with unknown ID -> downgraded to Text
        FlatItem {
            turn_index: 14,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "orphan_id_99".to_owned(),
                tool_name: Some("Grep".to_owned()),
                output_text: "stray output".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
    ];

    req.after_parse();

    // Expected items:
    // [0] User("Inspect files") - turn 0
    // [1] Assistant ToolCall("Read", call_auto_1, "{}") - turn 1
    // [2] Assistant ToolCall("Bash", call_auto_2, "{\"cmd\":\"ls\"}") - turn 1 (merged!)
    // [3] User ToolResult("Read", call_auto_1) - turn 2 (coerced to User!)
    // [4] User synthetic ToolResult("Bash", call_auto_2, is_error=true) - turn 2
    // [5] User downgraded Text("[tool_result (Grep)]: stray output") - turn 2
    assert_eq!(req.items.len(), 6);
    assert_eq!(req.items[0].turn_index, 0);
    assert_eq!(req.items[1].turn_index, 1);
    assert_eq!(req.items[2].turn_index, 1);
    assert_eq!(req.items[3].turn_index, 2);
    assert_eq!(req.items[4].turn_index, 2);
    assert_eq!(req.items[5].turn_index, 2);

    let read_id = match &req.items[1].block {
        FlatBlock::ToolCall {
            call_id,
            name,
            args_json,
            ..
        } => {
            assert_eq!(name, "Read");
            assert_eq!(args_json, "{}");
            assert!(!call_id.is_empty());
            call_id.clone()
        }
        other => panic!("expected Read ToolCall, got {other:?}"),
    };

    let bash_id = match &req.items[2].block {
        FlatBlock::ToolCall { call_id, name, .. } => {
            assert_eq!(name, "Bash");
            call_id.clone()
        }
        other => panic!("expected Bash ToolCall, got {other:?}"),
    };

    assert_eq!(req.items[3].role, FlatRole::User);
    match &req.items[3].block {
        FlatBlock::ToolResult {
            call_id,
            tool_name,
            output_text,
            is_error,
            ..
        } => {
            assert_eq!(call_id, &read_id);
            assert_eq!(tool_name.as_deref(), Some("Read"));
            assert_eq!(output_text, "file contents");
            assert!(!is_error);
        }
        other => panic!("expected paired Read ToolResult, got {other:?}"),
    }

    match &req.items[4].block {
        FlatBlock::ToolResult {
            call_id,
            tool_name,
            is_error,
            ..
        } => {
            assert_eq!(call_id, &bash_id);
            assert_eq!(tool_name.as_deref(), Some("Bash"));
            assert!(*is_error);
        }
        other => panic!("expected synthesized Bash ToolResult, got {other:?}"),
    }

    match &req.items[5].block {
        FlatBlock::Text { text, .. } => {
            assert_eq!(text, "[tool_result (Grep)]: stray output");
        }
        other => panic!("expected downgraded orphan text, got {other:?}"),
    }
}

#[test]
fn invariants_3_4_5_enforce_last_is_turn_undefined_scrub_global_scope_and_readonly_locks() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "claude-opus-4-6",
        true,
    ));

    req.directives = vec![
        // Official top-level boilerplate keeps `scope: "global"`
        SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: "# Harness".to_owned(),
            cache_control: Some(CacheControlMark::global_one_hour()),
            turn_controls: None,
        },
        // Third-party custom system has `scope: "global"` stripped (#3084) + `[undefined]` cleaned
        SystemDirective {
            origin: DirectiveOrigin::CustomSystem,
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: "Follow rules.[undefined] Keep ```[undefined]``` intact.".to_owned(),
            cache_control: Some(CacheControlMark::global_one_hour()),
            turn_controls: None,
        },
    ];

    let mut sys_ctx_reminder =
        FlatItem::user_text(0, "<system-reminder>\nCLAUDE.md\n</system-reminder>");
    sys_ctx_reminder.is_system_context = true;
    sys_ctx_reminder.cache_ttl = Some(CacheTtl::OneHour);
    sys_ctx_reminder.cache_scope = Some(CompactString::const_new("global"));

    let dirty_empty = FlatItem::user_text(0, "[undefined]");
    let real_user = FlatItem::user_text(
        0,
        "Real user question [undefined] with <pasted_content id=\"a1b2\">[undefined]</pasted_content id=\"a1b2\">",
    );
    let pure_pasted = FlatItem::user_text(
        0,
        "<pasted_content id=\"beef\">raw pasted payload</pasted_content id=\"beef\">",
    );
    let remote_img = FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Image,
            media_type: CompactString::const_new("image/png"),
            source: MediaSource::Url {
                url: "https://example.com/diagram.png".to_owned(),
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
    };

    req.items = vec![
        sys_ctx_reminder,
        dirty_empty,
        real_user,
        pure_pasted,
        remote_img,
    ];
    req.after_parse();

    // Invariant 3: OpenAiChat -> last_is_turn = true & has_client_cache_marks = true
    assert!(req.semantics.last_is_turn);
    assert!(req.semantics.has_client_cache_marks);

    // Invariant 4: official keeps global, custom strips global
    assert_eq!(
        req.directives[0]
            .cache_control
            .as_ref()
            .and_then(|c| c.scope.as_deref()),
        Some("global")
    );
    assert_eq!(
        req.directives[1]
            .cache_control
            .as_ref()
            .and_then(|c| c.scope.as_deref()),
        None
    );
    assert_eq!(
        req.directives[1].text,
        "Follow rules. Keep ```[undefined]``` intact."
    );

    // Pure "[undefined]" item dropped -> 4 items remain
    assert_eq!(req.items.len(), 4);
    assert_eq!(req.items[0].cache_scope, None);
    assert_eq!(req.items[0].cache_ttl, Some(CacheTtl::OneHour));

    // Pasted content inside real_user kept `[undefined]` untouched while outer `[undefined]` was scrubbed
    assert_eq!(
        req.first_real_user_text_for_fp3(),
        Some(
            "Real user question  with <pasted_content id=\"a1b2\">[undefined]</pasted_content id=\"a1b2\">"
        )
    );

    // Invariant 5: pure `<pasted_content>` and `Media` marked readonly_protected, remote image flagged
    assert!(req.items[2].readonly_protected);
    assert!(req.items[3].readonly_protected);
    assert!(req.facts.has_media);
    assert!(req.facts.has_remote_images);
}

#[test]
fn reminder_wrapper_detects_bare_and_cc_2_1_337_hex_id_idempotently() {
    let bare = "<system-reminder>\nProject rule A\n</system-reminder>";
    let (w_bare, inner_bare) = ReminderWrapper::detect_and_unwrap(bare);
    assert_eq!(w_bare, ReminderWrapper::BareSystemReminder);
    assert_eq!(inner_bare, "Project rule A");
    assert_eq!(w_bare.wrap_idempotent(bare, true), bare);

    let hex_id = "0123456789abcdef0123";
    let id_wrapped = format!(
        "<system-reminder id=\"{hex_id}\">\nProject rule B\n</system-reminder id=\"{hex_id}\">"
    );
    let (w_id, inner_id) = ReminderWrapper::detect_and_unwrap(&id_wrapped);
    assert_eq!(w_id, ReminderWrapper::IdSystemReminder(hex_id.to_owned()));
    assert_eq!(inner_id, "Project rule B");
    // Already wrapped -> idempotent no-op
    assert_eq!(w_id.wrap_idempotent(&id_wrapped, true), id_wrapped);

    // Mismatched closing hex ID must NOT unwrap
    let mismatched =
        "<system-reminder id=\"0123456789abcdef\">body</system-reminder id=\"ffffffffffffffff\">";
    let (w_mis, _) = ReminderWrapper::detect_and_unwrap(mismatched);
    assert_eq!(w_mis, ReminderWrapper::Plain);

    // Plain input wraps once with CC 2.1.337 override preamble
    let freshly_wrapped = w_id.wrap_idempotent("Custom system prompt", true);
    assert!(freshly_wrapped.starts_with(&format!("<system-reminder id=\"{hex_id}\">\n")));
    assert!(freshly_wrapped.contains(CC_USER_INSTRUCTIONS_OVERRIDE_PREAMBLE));
    assert_eq!(
        w_id.wrap_idempotent(&freshly_wrapped, true),
        freshly_wrapped
    );

    // Regression (#43 P2-4 & #46):
    // 1) Sibling `<system-reminder>A</system-reminder><system-reminder>B</system-reminder>` stays `Plain`
    //    (depth drops to 0 mid-string) and is NOT double-wrapped.
    // 2) Legitimately nested `<system-reminder>\n<system-reminder>\nA\n</system-reminder>\n</system-reminder>`
    //    unwraps cleanly as `BareSystemReminder` (depth `1 -> 2 -> 1`, never 0 mid-string) without dangling close tags!
    let concat_rem = "<system-reminder>A</system-reminder>\n<system-reminder>B</system-reminder>";
    let (w_concat, inner_concat) = ReminderWrapper::detect_and_unwrap(concat_rem);
    assert_eq!(w_concat, ReminderWrapper::Plain);
    assert_eq!(inner_concat, concat_rem);
    assert_eq!(
        ReminderWrapper::wrap_bare_idempotent(concat_rem, false),
        concat_rem
    );

    let nested_rem =
        "<system-reminder>\n<system-reminder>\nA\n</system-reminder>\n</system-reminder>";
    let (w_nested, inner_nested) = ReminderWrapper::detect_and_unwrap(nested_rem);
    assert_eq!(w_nested, ReminderWrapper::BareSystemReminder);
    assert_eq!(inner_nested, "<system-reminder>\nA\n</system-reminder>");
    assert_eq!(
        ReminderWrapper::find_leading_balanced_reminder_end(&format!("{nested_rem}\nHello user")),
        Some(nested_rem.len())
    );
}

#[test]
fn attempt_draft_cow_and_attempt_id_map_guarantee_zero_cross_attempt_pollution() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req.directives
        .push(SystemDirective::custom_leading("You are OpenCode."));
    req.items
        .push(FlatItem::user_text(0, "Read /Users/alice/app"));
    req.tools.push(FlatToolDef::function(
        "mcp__fs__read",
        Some("Read local file".to_owned()),
        json!({"type": "object"}),
    ));
    req.after_parse();

    let shared = Arc::new(req.clone());

    // Attempt 1 mutates draft heavily (simulating slot A / Gemini failover attempt)
    let mut attempt1 = AttemptDraft::from_shared(Arc::clone(&shared));
    assert!(attempt1.is_unmodified());
    attempt1.set_effective_model("gemini-2.5-pro");
    attempt1.directives_mut()[0].text = "You are a coding assistant.".to_owned();
    attempt1
        .id_map
        .record_tool_id("toolu_client_1", "toolu_feistel_99");
    attempt1.id_map.record_tool_name("mcp__fs__read", "fs_read");
    attempt1
        .id_map
        .record_path_mapping("/Users/alice/app", "/tmp/workspace");
    attempt1
        .id_map
        .record_redaction("[REDACTED_KEY_1]", "sk-super-secret-value");

    assert!(!attempt1.is_unmodified());
    assert_eq!(
        attempt1.id_map.to_client_tool_id("toolu_feistel_99"),
        "toolu_client_1"
    );
    assert_eq!(
        attempt1.id_map.to_client_tool_name("fs_read"),
        "mcp__fs__read"
    );
    assert_eq!(
        attempt1
            .id_map
            .restore_virtual_paths_in_text("Opened /tmp/workspace/src/lib.rs"),
        "Opened /Users/alice/app/src/lib.rs"
    );
    assert_eq!(
        attempt1
            .id_map
            .unmask_redacted_text("Token is [REDACTED_KEY_1]"),
        "Token is sk-super-secret-value"
    );
    // Security rule: Debug output of AttemptIdMap must NEVER leak raw secrets
    let dbg_str = format!("{:?}", attempt1.id_map);
    assert!(!dbg_str.contains("sk-super-secret-value"));
    assert!(dbg_str.contains("<1 redacted>"));

    // Attempt 2 starts from the exact same `Arc<NormalizedFlatRequest>` -> 100% clean!
    let attempt2 = AttemptDraft::from_shared(Arc::clone(&shared));
    assert!(attempt2.is_unmodified());
    assert_eq!(attempt2.effective_model(), "claude-sonnet-4-6");
    assert_eq!(attempt2.directives()[0].text, "You are OpenCode.");
    assert_eq!(*shared, req);
}

#[test]
fn flat_text_visitor_protects_fences_pasted_content_and_skips_non_text_assets() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "System BRAND outside `BRAND` and ```\nBRAND\n__GWIR_PROT_0__\n```",
    ));

    let mut sys_item = FlatItem::user_text(0, "# userEmail\nalice@example.com\nBRAND");
    sys_item.is_system_context = true;

    let user_item = FlatItem::user_text(
        0,
        "User BRAND and <pasted_content id=\"c0de\">BRAND inside pasted</pasted_content id=\"c0de\">",
    );
    let media_item = FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Image,
            media_type: CompactString::const_new("image/png"),
            source: MediaSource::Base64 {
                data: "BRAND_BASE64_PAYLOAD".to_owned(),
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
    };
    let signed_thinking = FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("Signed BRAND thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-1")),
                "BRAND_SIG_1234567890",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    };
    let post_asst_user = FlatItem::user_text(2, "Turn 2 BRAND text");

    req.items = vec![
        sys_item,
        user_item,
        media_item,
        signed_thinking,
        post_asst_user,
    ];
    req.tools.push(FlatToolDef::function(
        "BRAND_tool_name",
        Some("Tool BRAND description with `BRAND`".to_owned()),
        json!({"description": "BRAND_schema_untouched"}),
    ));
    req.after_parse();

    let shared = Arc::new(req);

    // 1) `system_context_only()` touches only directive + `is_system_context` item
    let mut draft_sys = AttemptDraft::from_shared(Arc::clone(&shared));
    let changed_sys = FlatTextVisitor::new(TextVisitorScope::system_context_only()).visit_draft(
        &mut draft_sys,
        |_, s| {
            if s.contains("alice@example.com") {
                Cow::Owned(s.replace("alice@example.com", "REDACTED"))
            } else {
                Cow::Borrowed(s)
            }
        },
    );
    assert_eq!(changed_sys, 1);

    // 2) `leading_only()` freezes post-assistant turns while shielding code fences & pasted_content
    let mut draft_lead = AttemptDraft::from_shared(Arc::clone(&shared));
    FlatTextVisitor::new(TextVisitorScope::leading_only()).visit_draft(&mut draft_lead, |_, s| {
        if s.contains("BRAND") {
            Cow::Owned(s.replace("BRAND", "CLEAN"))
        } else {
            Cow::Borrowed(s)
        }
    });

    assert_eq!(
        draft_lead.directives()[0].text,
        "System CLEAN outside `BRAND` and ```\nBRAND\n__GWIR_PROT_0__\n```"
    );
    match &draft_lead.items()[1].block {
        FlatBlock::Text { text, .. } => {
            assert_eq!(
                text,
                "User CLEAN and <pasted_content id=\"c0de\">BRAND inside pasted</pasted_content id=\"c0de\">"
            );
        }
        other => panic!("unexpected block: {other:?}"),
    }
    // Media base64, signed thinking, Turn 2 user text, tool name & schema are 100% untouched
    match &draft_lead.items()[2].block {
        FlatBlock::Media(m) => {
            assert_eq!(
                m.source,
                MediaSource::Base64 {
                    data: "BRAND_BASE64_PAYLOAD".to_owned()
                }
            );
        }
        other => panic!("unexpected block: {other:?}"),
    }
    match &draft_lead.items()[3].block {
        FlatBlock::Thinking {
            text, signature, ..
        } => {
            assert_eq!(text.as_deref(), Some("Signed BRAND thought"));
            assert_eq!(
                signature.as_ref().unwrap().raw_signature,
                "BRAND_SIG_1234567890"
            );
        }
        other => panic!("unexpected block: {other:?}"),
    }
    match &draft_lead.items()[4].block {
        FlatBlock::Text { text, .. } => assert_eq!(text, "Turn 2 BRAND text"),
        other => panic!("unexpected block: {other:?}"),
    }

    // 3) `tools_only()` mutates `tools[].description` only, leaving `name` and `input_schema` untouched
    let mut draft_tools = AttemptDraft::from_shared(Arc::clone(&shared));
    let tool_edits = FlatTextVisitor::new(TextVisitorScope::tools_only())
        .visit_draft(&mut draft_tools, |_, s| {
            Cow::Owned(s.replace("BRAND", "CLEAN"))
        });
    assert_eq!(tool_edits, 1);
    assert_eq!(draft_tools.tools()[0].name, "BRAND_tool_name");
    assert_eq!(
        draft_tools.tools()[0].description.as_deref(),
        Some("Tool CLEAN description with `BRAND`")
    );
    assert_eq!(
        draft_tools.tools()[0].input_schema,
        json!({"description": "BRAND_schema_untouched"})
    );
}

#[test]
fn flat_stream_event_and_result_collector_preserve_zero_arg_tools_and_detect_truncation() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_tool_id("toolu_orig_1", "toolu_feistel_1");
    id_map.record_tool_name("mcp__git__status", "git_status");

    let sig = VendorSignature::new(
        VendorProto::Anthropic,
        Some(CompactString::const_new("acct-1")),
        "sig_xyz",
    );

    let mut raw_events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_01".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(120),
            cache_read_input_tokens: Some(100),
            ..FlatUsage::default()
        }),
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: None,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "Checking repo...".to_owned(),
        },
        FlatStreamEvent::ThinkingSignature {
            index: 0,
            signature: sig.clone(),
        },
        FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::AnthropicRedactedThinking {
                data: "enc_blob".to_owned(),
                origin_account_id: None,
            },
        },
        FlatStreamEvent::TextDelta {
            index: 2,
            text: "Running status.".to_owned(),
            phase: None,
        },
        FlatStreamEvent::TextSignature {
            index: 2,
            signature: sig.clone(),
        },
        // Zero-arg tool emitting an empty `""` delta (#2101)
        FlatStreamEvent::ToolCallStart {
            index: 3,
            call_id: "toolu_feistel_1".to_owned(),
            name: "git_status".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 3,
            call_id: Some("toolu_feistel_1".to_owned()),
            partial_json: String::new(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 3,
            call_id: Some("toolu_feistel_1".to_owned()),
        },
        // Nameless tool call -> must be filtered out
        FlatStreamEvent::ToolCallStart {
            index: 4,
            call_id: "toolu_nameless".to_owned(),
            name: String::new(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallEnd {
            index: 4,
            call_id: None,
        },
        FlatStreamEvent::SearchResult {
            index: 5,
            query: Some("rust gateway".to_owned()),
            payload: json!({"hits": 1}),
        },
        FlatStreamEvent::MediaOutput {
            index: 6,
            media: FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("image/png"),
                source: MediaSource::Base64 {
                    data: "AAEC".to_owned(),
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
        FlatStreamEvent::KeepAlive,
        FlatStreamEvent::Usage(FlatUsage {
            output_tokens: Some(42),
            ..FlatUsage::default()
        }),
        // Upstream sent EndTurn despite emitting a tool call -> collector promotes to ToolUse
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ];

    for ev in &mut raw_events {
        ev.apply_reverse_mappings(&id_map);
    }

    let mut collector = FlatResultCollector::new();
    collector.extend_events(raw_events);
    let collected = collector.finish().expect("valid complete stream");

    assert_eq!(collected.message_id, "msg_01");
    assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
    assert_eq!(collected.usage.input_tokens, Some(120));
    assert_eq!(collected.usage.cache_read_input_tokens, Some(100));
    assert_eq!(collected.usage.output_tokens, Some(42));
    assert_eq!(collected.search_results.len(), 1);
    assert_eq!(collected.blocks.len(), 5);

    match &collected.blocks[3] {
        FlatBlock::ToolCall {
            call_id,
            name,
            args_json,
            ..
        } => {
            assert_eq!(call_id, "toolu_orig_1");
            assert_eq!(name, "mcp__git__status");
            assert_eq!(args_json, "{}");
        }
        other => panic!("expected restored zero-arg ToolCall, got {other:?}"),
    }

    // Truncated stream (missing ToolCallEnd) must fail closed
    let mut truncated = FlatResultCollector::new();
    truncated.push(FlatStreamEvent::ToolCallStart {
        index: 0,
        call_id: "call_1".to_owned(),
        name: "Read".to_owned(),
        signature: None,
        is_custom: false,
        namespace: None,
    });
    truncated.push(FlatStreamEvent::Stop {
        reason: FlatStopReason::ToolUse,
        stop_sequence: None,
        safeguard_results: None,
    });
    assert!(matches!(
        truncated.finish(),
        Err(IrError::TruncatedStream(_))
    ));

    // Error event must fail closed
    let mut errored = FlatResultCollector::new();
    errored.push(FlatStreamEvent::Error(CanonicalStreamError {
        code: CompactString::const_new("overloaded_error"),
        message: "Overloaded".to_owned(),
        status: 529,
        retryable: true,
        is_context_length_exceeded: false,
    }));
    assert!(matches!(
        errored.finish(),
        Err(IrError::StreamError { status: 529, .. })
    ));
}

#[test]
fn reverse_mappings_restore_git_shas_without_cyclic_double_rewrite_and_collector_preserves_sealed_thinking()
 {
    let mut id_map = AttemptIdMap::new();
    // Cyclic / chained collisions across SHAs, virtual paths, and redaction placeholders.
    id_map.record_git_sha("bbbb2222", "aaaa1111");
    id_map.record_git_sha("cccc3333", "bbbb2222");
    id_map.record_path_mapping("/tmp/work", "/srv/slot/workspace");
    id_map.record_path_mapping("/Users/alice/real", "/tmp/work");
    id_map.record_redaction("[REDACTED_OUTER_1]", "literal-[REDACTED_INNER_2]-payload");
    id_map.record_redaction("[REDACTED_INNER_2]", "SHOULD_NOT_EXPAND");

    // Wildcard tool param fallback + stale overwrite cleanup.
    id_map.record_tool_param_name("*", "toolSummary", "_kin_tool_summary");
    id_map.record_tool_param_name("bash", "cwd", "workdir_old");
    id_map.record_tool_param_name("bash", "cwd", "workdir_new");
    assert_eq!(
        id_map.to_upstream_tool_param("read_file", "toolSummary"),
        "_kin_tool_summary"
    );
    assert_eq!(
        id_map.to_client_tool_param("read_file", "_kin_tool_summary"),
        "toolSummary"
    );
    assert_eq!(
        id_map.to_client_tool_param("bash", "workdir_old"),
        "workdir_old"
    );
    assert_eq!(id_map.to_client_tool_param("bash", "workdir_new"), "cwd");

    let mut events = vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_r14".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ThinkingStart {
            index: 0,
            item_id: None,
        },
        FlatStreamEvent::ThinkingDelta {
            index: 0,
            text: "Inspecting /srv/slot/workspace/lib.rs at aaaa1111".to_owned(),
        },
        FlatStreamEvent::ThinkingSignature {
            index: 0,
            signature: VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-r14")),
                "sig_think_0",
            ),
        },
        FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::AnthropicRedactedThinking {
                data: "enc_blob".to_owned(),
                origin_account_id: None,
            },
        },
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "Commits aaaa1111 -> bbbb2222, secret=[REDACTED_OUTER_1]".to_owned(),
            phase: None,
        },
        FlatStreamEvent::ToolCallStart {
            index: 2,
            call_id: "call_up".to_owned(),
            name: "git_show".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 2,
            call_id: None,
            partial_json: r#"{"rev":"aaaa1111","cwd":"/srv/slot/workspace"}"#.to_owned(),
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

    for ev in &mut events {
        ev.apply_reverse_mappings(&id_map);
    }

    let mut collector = FlatResultCollector::new();
    collector.extend_events(events);
    let collected = collector.finish().expect("collector finishes cleanly");

    assert_eq!(collected.blocks.len(), 3);
    match &collected.blocks[0] {
        FlatBlock::Thinking {
            text,
            signature,
            sealed,
        } => {
            assert_eq!(
                text.as_deref(),
                Some("Inspecting /tmp/work/lib.rs at bbbb2222")
            );
            assert!(signature.is_some());
            assert!(sealed.is_some());
        }
        other => panic!("expected Thinking block with text+signature+sealed, got {other:?}"),
    }
    match &collected.blocks[1] {
        FlatBlock::Text { text, .. } => {
            assert_eq!(
                text,
                "Commits bbbb2222 -> cccc3333, secret=literal-[REDACTED_INNER_2]-payload"
            );
        }
        other => panic!("expected Text block, got {other:?}"),
    }
    match &collected.blocks[2] {
        FlatBlock::ToolCall { args_json, .. } => {
            assert_eq!(args_json, r#"{"rev":"bbbb2222","cwd":"/tmp/work"}"#);
        }
        other => panic!("expected ToolCall block, got {other:?}"),
    }
}

#[test]
fn caller_cwd_validate_and_extract_match_shared_golden_fixture() {
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../test/fixtures/caller-cwd-parity.json");
    let raw = std::fs::read_to_string(&fixture_path).unwrap_or_else(|e| {
        panic!(
            "failed to read golden fixture {}: {e}",
            fixture_path.display()
        )
    });
    let fixture: serde_json::Value = serde_json::from_str(&raw).expect("valid fixture json");

    let validate_cases = fixture["validate_cases"]
        .as_array()
        .expect("validate_cases array");
    assert!(
        validate_cases.len() >= 30,
        "expected comprehensive validate_cases"
    );
    for case in validate_cases {
        let name = case["name"].as_str().unwrap();
        let input = case["input"].as_str().unwrap();
        let expected = case["expected"].as_str().map(str::to_owned);
        assert_eq!(
            validate_caller_cwd(input),
            expected,
            "validate_caller_cwd mismatch on golden case `{name}` (input={input:?})"
        );
    }

    let extract_cases = fixture["extract_cases"]
        .as_array()
        .expect("extract_cases array");
    assert!(
        extract_cases.len() >= 12,
        "expected comprehensive extract_cases"
    );
    for case in extract_cases {
        let name = case["name"].as_str().unwrap();
        let body = &case["body"];
        let expected = case["expected"].as_str().map(str::to_owned);
        assert_eq!(
            extract_caller_cwd_from_json_body(body),
            expected,
            "extract_caller_cwd_from_json_body mismatch on golden case `{name}`"
        );

        // Mirror the JSON body into an AttemptDraft to prove 100% parity between
        // JSON-body extraction and IR AttemptDraft extraction.
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        if let Some(sys) = body.get("system") {
            match sys {
                serde_json::Value::String(s) => {
                    req.directives.push(SystemDirective::custom_leading(s));
                }
                serde_json::Value::Array(arr) => {
                    for b in arr {
                        if let Some(s) = b
                            .as_str()
                            .or_else(|| b.get("text").and_then(serde_json::Value::as_str))
                        {
                            req.directives.push(SystemDirective::custom_leading(s));
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(msgs) = body.get("messages").and_then(serde_json::Value::as_array) {
            for (idx, msg) in msgs.iter().enumerate() {
                let role = msg
                    .get("role")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("user");
                let mut chunks: Vec<&str> = Vec::new();
                if let Some(c) = msg.get("content") {
                    match c {
                        serde_json::Value::String(s) => chunks.push(s.as_str()),
                        serde_json::Value::Array(arr) => {
                            for b in arr {
                                if let Some(s) = b
                                    .as_str()
                                    .or_else(|| b.get("text").and_then(serde_json::Value::as_str))
                                {
                                    chunks.push(s);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                for text in chunks {
                    match role {
                        "system" | "developer" => req.directives.push(SystemDirective {
                            origin: DirectiveOrigin::OfficialHarness(
                                OfficialHarnessKind::OfficialEnvBlock,
                            ),
                            role_hint: DirectiveRole::System,
                            position: DirectivePos::AfterItem(req.items.len()),
                            wrapper: ReminderWrapper::Plain,
                            text: text.to_owned(),
                            cache_control: None,
                            turn_controls: None,
                        }),
                        "assistant" => {
                            req.items.push(FlatItem::assistant_text(idx as u32, text));
                        }
                        _ => {
                            req.items.push(FlatItem::user_text(idx as u32, text));
                        }
                    }
                }
            }
        }
        let draft = AttemptDraft::from_shared(Arc::new(req));
        assert_eq!(
            extract_caller_cwd_from_draft(&draft),
            expected,
            "extract_caller_cwd_from_draft mismatch on golden case `{name}`"
        );
    }
}

#[test]
fn cross_os_caller_cwd_detection_derivation_and_json_safe_restoration() {
    assert_eq!(
        detect_cwd_os_family("/Users/alice/my-repo"),
        Some(CwdOsFamily::Darwin)
    );
    assert_eq!(
        detect_cwd_os_family(r"C:\Users\bob\win-app"),
        Some(CwdOsFamily::Win32)
    );
    assert_eq!(
        detect_cwd_os_family("/home/carol/service"),
        Some(CwdOsFamily::Linux)
    );
    assert_eq!(detect_cwd_os_family("/workspace/neutral"), None);

    // Same OS -> None (no virtualization needed)
    assert_eq!(
        derive_cross_os_virtual_cwd("/home/carol/service", CwdOsFamily::Linux, None),
        None
    );
    assert_eq!(
        derive_cross_os_virtual_cwd("/Users/alice/my-repo", CwdOsFamily::Darwin, None),
        None
    );
    assert_eq!(
        derive_cross_os_virtual_cwd(r"C:\Users\bob\win-app", CwdOsFamily::Win32, None),
        None
    );

    // macOS / Windows -> Linux slot (with custom effective_work_root and stale non-Linux root fallback)
    assert_eq!(
        derive_cross_os_virtual_cwd(
            "/Users/alice/My Repo!",
            CwdOsFamily::Linux,
            Some("/home/dev/work")
        )
        .as_deref(),
        Some("/home/dev/work/my-repo")
    );
    assert_eq!(
        derive_cross_os_virtual_cwd(
            r"C:\Users\bob\win-app",
            CwdOsFamily::Linux,
            Some("/Users/stale/work")
        )
        .as_deref(),
        Some("/home/user/work/win-app")
    );

    // Linux -> virtual darwin / win32 slots
    assert_eq!(
        derive_cross_os_virtual_cwd(
            "/home/carol/api-server",
            CwdOsFamily::Darwin,
            Some("/Users/slotdev/work")
        )
        .as_deref(),
        Some("/Users/slotdev/work/api-server")
    );
    assert_eq!(
        derive_cross_os_virtual_cwd(
            "/home/carol/api-server",
            CwdOsFamily::Win32,
            Some(r"C:\Users\slotdev\work")
        )
        .as_deref(),
        Some(r"C:\Users\slotdev\work\api-server")
    );

    // Non-ASCII basename produces deterministic ASCII fallback slug
    let derived_unicode = derive_cross_os_virtual_cwd(
        "/Users/alice/项目",
        CwdOsFamily::Linux,
        Some("/home/dev/work"),
    )
    .unwrap();
    assert!(derived_unicode.starts_with("/home/dev/work/project-"));
    assert_eq!(
        derived_unicode,
        derive_cross_os_virtual_cwd(
            "/Users/alice/项目",
            CwdOsFamily::Linux,
            Some("/home/dev/work")
        )
        .unwrap()
    );

    assert_eq!(
        detect_cwd_os_family(r"c:\users\bob\win-app"),
        Some(CwdOsFamily::Win32)
    );
    // P2-2: `/users/...` matches Darwin case-insensitively (aligned with CRAG `alignCallerCwdToMachineProfileJs`).
    assert_eq!(
        detect_cwd_os_family("/users/alice/my-repo"),
        Some(CwdOsFamily::Darwin)
    );
    assert_eq!(detect_cwd_os_family("/users"), Some(CwdOsFamily::Darwin));
    // JSON-safe restoration escapes Windows backslashes and normalizes cross-OS suffix separators
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\bob\win-app", "/home/dev/work/win-app");
    assert_eq!(
        id_map.restore_virtual_paths_in_text("Opened /home/dev/work/win-app/src/lib.rs"),
        r"Opened C:\Users\bob\win-app\src\lib.rs"
    );
    let restored_json = id_map
        .restore_virtual_paths_in_json(r#"{"file_path":"/home/dev/work/win-app/src/lib.rs"}"#);
    let parsed: serde_json::Value = serde_json::from_str(&restored_json).expect("valid JSON");
    assert_eq!(parsed["file_path"], r"C:\Users\bob\win-app\src\lib.rs");

    // UNC path and quote characters in client path escape validly in JSON restoration (B3)
    let mut unc_map = AttemptIdMap::new();
    unc_map.record_path_mapping(r"\\srv\share\proj", "/home/dev/work/proj");
    let unc_json = unc_map.restore_virtual_paths_in_json(r#"{"p":"/home/dev/work/proj/a/b.rs"}"#);
    let parsed_unc: serde_json::Value = serde_json::from_str(&unc_json).expect("valid UNC JSON");
    assert_eq!(parsed_unc["p"], r"\\srv\share\proj\a\b.rs");

    // Reverse path aliases keep primary forward mapping intact while restoring all upstream variants
    let mut win_slot_map = AttemptIdMap::new();
    win_slot_map.record_path_mapping("/home/carol/app", r"C:\Users\slot\work\app");
    win_slot_map.record_reverse_path_alias(r"C:\\Users\\slot\\work\\app", "/home/carol/app");
    win_slot_map.record_reverse_path_alias("C:/Users/slot/work/app", "/home/carol/app");
    assert_eq!(
        win_slot_map.to_slot_path("/home/carol/app"),
        r"C:\Users\slot\work\app"
    );
    assert_eq!(
        win_slot_map.restore_virtual_paths_in_text(r"Read C:\Users\slot\work\app\main.rs"),
        "Read /home/carol/app/main.rs"
    );
    assert_eq!(
        win_slot_map
            .restore_virtual_paths_in_json(r#"{"p":"C:\\Users\\slot\\work\\app\\main.rs"}"#),
        r#"{"p":"/home/carol/app/main.rs"}"#
    );
    assert_eq!(
        win_slot_map.restore_virtual_paths_in_json(r#"{"p":"C:\\Users\\slot\\work\\app/main.rs"}"#),
        r#"{"p":"/home/carol/app/main.rs"}"#
    );
    assert_eq!(
        win_slot_map.restore_virtual_paths_in_json(
            r#"{"text":"Read C:\\Users\\slot\\work\\app\\main.rs\nNext"}"#
        ),
        r#"{"text":"Read /home/carol/app/main.rs\nNext"}"#
    );
}

#[test]
fn restore_virtual_paths_enforces_token_boundaries_without_corrupting_sibling_prefixes() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping("/Users/alice/app", "/home/slot/app");

    // Sibling prefix `/home/slot/apple/src/main.rs` MUST remain intact while
    // `/home/slot/app/src/main.rs` restores cleanly in the same string.
    assert_eq!(
        id_map.restore_virtual_paths_in_text(
            "Compare /home/slot/apple/src/main.rs and /home/slot/app/src/main.rs"
        ),
        "Compare /home/slot/apple/src/main.rs and /Users/alice/app/src/main.rs"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text("/home/slot/apple/src/main.rs"),
        "/home/slot/apple/src/main.rs"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json(
            r#"{"sibling":"/home/slot/apple/src/main.rs","target":"/home/slot/app/src/main.rs"}"#
        ),
        r#"{"sibling":"/home/slot/apple/src/main.rs","target":"/Users/alice/app/src/main.rs"}"#
    );
    // Preceding identifier / URL scheme guards stay intact too.
    assert_eq!(
        id_map.restore_virtual_paths_in_text("https:///home/slot/app/src/main.rs"),
        "https:///home/slot/app/src/main.rs"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text("prefix_/home/slot/app/src/main.rs"),
        "prefix_/home/slot/app/src/main.rs"
    );

    // Prose punctuation & markup delimiters restore cleanly, while segment continuations stay guarded.
    assert_eq!(
        id_map.restore_virtual_paths_in_text(
            "Updated /home/slot/app. See /home/slot/app.\nAlso /home/slot/app... <cwd>/home/slot/app</cwd> **/home/slot/app** |/home/slot/app| /home/slot/app?q=1 /home/slot/app! /home/slot/app&a /home/slot/app#h /home/slot/app=1"
        ),
        "Updated /Users/alice/app. See /Users/alice/app.\nAlso /Users/alice/app... <cwd>/Users/alice/app</cwd> **/Users/alice/app** |/Users/alice/app| /Users/alice/app?q=1 /Users/alice/app! /Users/alice/app&a /Users/alice/app#h /Users/alice/app=1"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text(
            "/home/slot/app_2/x /home/slot/app-v2/x /home/slot/app.bak /home/slot/app.rs"
        ),
        "/home/slot/app_2/x /home/slot/app-v2/x /home/slot/app.bak /home/slot/app.rs"
    );

    // Shorter-key fallback: when `/home/slot/app` fails trailing boundary on `/home/slot/apple/x`,
    // fall back to shorter registered prefix `/home/slot` -> `/Users/alice`.
    let mut nested = AttemptIdMap::new();
    nested.record_path_mapping("/Users/alice/my-app", "/home/slot/app");
    nested.record_path_mapping("/Users/alice", "/home/slot");
    assert_eq!(
        nested.restore_virtual_paths_in_text(
            "/home/slot/apple/x /home/slot/app_2/x /home/slot/app-v2/x /home/slot/app.bak /home/slot/app/src/main.rs /home/slot/app."
        ),
        "/Users/alice/apple/x /Users/alice/app_2/x /Users/alice/app-v2/x /Users/alice/app.bak /Users/alice/my-app/src/main.rs /Users/alice/my-app."
    );
    assert!(nested.is_incomplete_virtual_path_prefix("/home/slot/app"));
    assert!(nested.is_incomplete_virtual_path_prefix("/home/slot/ap"));
    assert!(nested.is_incomplete_virtual_path_prefix("/home/slot/app."));
    assert!(!nested.is_incomplete_virtual_path_prefix("/home/slot/app/"));

    // Cross-OS prose punctuation + shorter-key fallback (Linux slot -> Win32 caller).
    let mut win_map = AttemptIdMap::new();
    win_map.record_path_mapping(r"C:\Users\bob\win-repo", "/home/kvmdev/work/win-repo");
    win_map.record_path_mapping(r"C:\Users\bob", "/home/kvmdev/work");
    assert_eq!(
        win_map.restore_virtual_paths_in_text(
            "updated /home/kvmdev/work/win-repo. Also /home/kvmdev/work/win-repo-2/src/lib.rs"
        ),
        r"updated C:\Users\bob\win-repo. Also C:\Users\bob\win-repo-2\src\lib.rs"
    );
}

#[test]
fn bare_cwd_key_counts_only_inside_an_environment_section() {
    let cwd = "/home/localuser/demo-project";
    let env = |eol: &str| format!("# Environment{eol} - cwd: {cwd}{eol} - Platform: darwin");
    for text in [
        env("\n"),
        env("\r\n"),
        format!("# Environment\n * CWD:   {cwd}  "),
        format!("<env>\ncwd: {cwd}\n</env>"),
    ] {
        assert_eq!(
            extract_caller_cwd_from_texts(&[&text]).as_deref(),
            Some(cwd),
            "{text:?}"
        );
    }
    // Every labelled tier still wins over a bare `cwd:` line.
    let labelled = format!("{}\n - Working directory: /home/localuser/other", env("\n"));
    assert_eq!(
        extract_caller_cwd_from_texts(&[&labelled]).as_deref(),
        Some("/home/localuser/other")
    );
    for prose in [
        format!("cwd: {cwd}"),
        format!("Deploy notes\n - cwd: {cwd}"),
        format!("# Environment Variables\n - cwd: {cwd}"),
        format!("# Environment\n - Platform: darwin\n# Project\n - cwd: {cwd}"),
        format!("<env>\n</env>\ncwd: {cwd}"),
        "# Environment\n - cwd: relative/dir".to_owned(),
        "# Environment\n - cwd: /run/kin/work/probe".to_owned(),
    ] {
        assert_eq!(extract_caller_cwd_from_texts(&[&prose]), None, "{prose:?}");
    }
}

#[test]
fn bare_cwd_key_ignores_code_fences_and_unclosed_env_tags() {
    let p = "/Users/example/repo";
    for text in [
        format!("Explain this config:\n```yaml\n# Environment\ncwd: {p}\nrun: make\n```"),
        format!("Explain this config:\n~~~yaml\n# Environment\ncwd: {p}\nrun: make\n~~~"),
        format!("# Environment\n - Platform: linux\n```yaml\ncwd: {p}\n```"),
        format!("Notes\n<env>\ncwd: {p}\nrun: make"),
        format!("Intro\n<env>\n# Project\n - cwd: {p}"),
        // A shorter or different closer does not end the fence; an unclosed fence runs to the end.
        format!("````\n```\n# Environment\ncwd: {p}\n````"),
        format!("```\n# Environment\ncwd: {p}\n~~~"),
        format!("<env>\n```\n</env>\n```\ncwd: {p}"),
    ] {
        assert_eq!(extract_caller_cwd_from_texts(&[&text]), None, "{text:?}");
    }
    // Real sections around a closed fence still count.
    for text in [
        format!("```sh\nmake\n```\n# Environment\n - cwd: {p}"),
        format!("<ENV>\nPlatform: linux\ncwd: {p}\n</ENV>"),
        format!("~~~\nx\n~~~\n<env>\ncwd: {p}\n</env>"),
    ] {
        assert_eq!(
            extract_caller_cwd_from_texts(&[&text]).as_deref(),
            Some(p),
            "{text:?}"
        );
    }
}

#[test]
fn restore_virtual_paths_rejects_remote_urls_and_invalid_prefix_boundaries() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\admin", "/home/techacc");
    id_map.record_reverse_path_alias("file:///home/techacc", "file:///C:/Users/admin");
    id_map.record_path_mapping(
        r"C:\Users\admin\.claude\projects\C--Users-admin-demo",
        "/home/techacc/.claude/projects/-home-techacc-demo",
    );
    id_map.record_path_mapping(
        ".claude/projects/C--Users-admin-demo",
        ".claude/projects/-home-techacc-demo",
    );

    // Remote URLs (including IPv6 `[::1]`, `key=https://...`, and double-slash paths) and
    // invalid preceding `/`, `\`, `-` boundaries MUST NOT be rewritten.
    for untouched in [
        "https://[::1]/home/techacc/main.rs",
        "http://[::1]:8080/home/techacc/main.rs",
        "https://example.com//home/techacc/main.rs",
        "ftp://files.local/home/techacc/main.rs",
        "s3://bucket/home/techacc/main.rs",
        "[link](https://[::1]/home/techacc/main.rs)",
        "[https://[::1]/home/techacc/main.rs]",
        "origin=https://[::1]/home/techacc/main.rs",
        "endpoint=https://example.com/?p=/home/techacc/main.rs",
        "URL:https://[::1]/home/techacc/main.rs",
        "/var/log//home/techacc/main.rs",
        "my-app-/home/techacc/main.rs",
        "foo -/home/techacc/main.rs",
        "---/home/techacc/main.rs",
        r"foo\/home/techacc/main.rs",
        "/var/log/file:///home/techacc/main.rs",
        "my-file:///home/techacc/main.rs",
        "https://example.com/.claude/projects/-home-techacc-demo/memory",
    ] {
        assert_eq!(
            id_map.restore_virtual_paths_in_text(untouched),
            untouched,
            "must leave untouched: {untouched}"
        );
        // 1-byte streaming parity for every untouched boundary case.
        let mut r = StreamingPathAndShaRestorer::new();
        let mut streamed = String::new();
        for ch in untouched.chars() {
            streamed.push_str(&r.push(&ch.to_string(), &id_map, false));
        }
        streamed.push_str(&r.flush(&id_map, false));
        assert_eq!(
            streamed, untouched,
            "1-byte streaming must leave untouched: {untouched}"
        );
    }

    // Valid `file://` URI links, relative `~/.claude/projects/...`, unified-diff line-start `-`,
    // and JSON newline escapes restore cleanly (including across 1-byte streaming splits).
    assert_eq!(
        id_map.restore_virtual_paths_in_text("[main.rs](file:///home/techacc/main.rs)"),
        "[main.rs](file:///C:/Users/admin/main.rs)"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text("~/.claude/projects/-home-techacc-demo/memory"),
        "~/.claude/projects/C--Users-admin-demo/memory"
    );
    let diff_text = "@@ -1,2 +1,2 @@\n-/home/techacc/old.rs\n+/home/techacc/new.rs\n-file:///home/techacc/old.rs";
    let expected_diff = "@@ -1,2 +1,2 @@\n-C:\\Users\\admin\\old.rs\n+C:\\Users\\admin\\new.rs\n-file:///C:/Users/admin/old.rs";
    assert_eq!(
        id_map.restore_virtual_paths_in_text(diff_text),
        expected_diff
    );
    let mut diff_r = StreamingPathAndShaRestorer::new();
    let mut diff_streamed = String::new();
    for ch in diff_text.chars() {
        diff_streamed.push_str(&diff_r.push(&ch.to_string(), &id_map, false));
    }
    diff_streamed.push_str(&diff_r.flush(&id_map, false));
    assert_eq!(diff_streamed, expected_diff);

    assert_eq!(
        id_map.restore_virtual_paths_in_json(
            r#"{"text":"https://[::1]/home/techacc\n/home/techacc/main.rs","diff":"-/home/techacc/old.rs\n-/home/techacc/old2.rs","cmd":"rm -/home/techacc/keep"}"#
        ),
        r#"{"text":"https://[::1]/home/techacc\nC:\\Users\\admin\\main.rs","diff":"-C:\\Users\\admin\\old.rs\n-C:\\Users\\admin\\old2.rs","cmd":"rm -/home/techacc/keep"}"#
    );

    // Cyclic collision streaming regression: restored client path `/home/techacc` MUST NEVER be
    // re-held or double-rewritten into `C:\Users\admin` on subsequent chunks!
    let mut collide_map = AttemptIdMap::new();
    collide_map.record_path_mapping(r"C:\Users\admin", "/home/techacc");
    collide_map.record_path_mapping("/home/techacc", "/home/techacc-u2");
    let mut col_r = StreamingPathAndShaRestorer::new();
    let mut col_out = String::new();
    col_out.push_str(&col_r.push("See /home/techacc-u2/foo", &collide_map, false));
    col_out.push_str(&col_r.push("/bar.rs\n", &collide_map, false));
    col_out.push_str(&col_r.flush(&collide_map, false));
    assert_eq!(col_out, "See /home/techacc/foo/bar.rs\n");

    // Even without an explicit `file://` reverse alias, cross-OS Windows mapping must NEVER mangle
    // `file:///home/techacc/main.rs` into `file://C:\Users\admin\main.rs`, whereas same-OS POSIX
    // `file:///home/slot/app` still restores cleanly.
    let mut cross_no_uri = AttemptIdMap::new();
    cross_no_uri.record_path_mapping(r"C:\Users\admin", "/home/techacc");
    assert_eq!(
        cross_no_uri.restore_virtual_paths_in_text("file:///home/techacc/main.rs"),
        "file:///home/techacc/main.rs"
    );
    let mut posix_no_uri = AttemptIdMap::new();
    posix_no_uri.record_path_mapping("/Users/admin", "/home/techacc");
    assert_eq!(
        posix_no_uri.restore_virtual_paths_in_text("[a](file:///home/techacc/main.rs)"),
        "[a](file:///Users/admin/main.rs)"
    );
}

#[test]
fn apply_reverse_mappings_restores_responses_local_tool_items_only() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\admin", "/home/techacc");

    // 1. `ResponsesCallbackItemAdded` (`shell_call`) restores `action` while keeping identifiers intact.
    let mut added_shell = FlatStreamEvent::SealedThinking {
        index: 0,
        sealed: SealedBlob::ResponsesCallbackItemAdded {
            item: json!({
                "type": "shell_call",
                "id": "sh_/home/techacc/1",
                "call_id": "call_/home/techacc/1",
                "status": "in_progress",
                "action": {
                    "commands": ["cat /home/techacc/repo/main.rs"]
                }
            }),
        },
    };
    added_shell.apply_reverse_mappings(&id_map);
    let FlatStreamEvent::SealedThinking {
        sealed: SealedBlob::ResponsesCallbackItemAdded { item },
        ..
    } = added_shell
    else {
        panic!("expected ResponsesCallbackItemAdded");
    };
    assert_eq!(item["id"], "sh_/home/techacc/1");
    assert_eq!(item["call_id"], "call_/home/techacc/1");
    assert_eq!(item["type"], "shell_call");
    assert_eq!(item["status"], "in_progress");
    assert_eq!(
        item["action"]["commands"][0],
        r"cat C:\Users\admin\repo\main.rs"
    );

    // 2. `Opaque(OpenAiResponses)` for `local_shell_call`, `apply_patch_call`, and `*_output`
    //    (including embedded JSON string in `local_shell_call_output.output`).
    for (mut payload, check_ptr, expected) in [
        (
            json!({
                "type": "local_shell_call",
                "id": "lsh_1",
                "call_id": "call_lsh_1",
                "status": "completed",
                "action": {
                    "type": "exec",
                    "command": ["bash", "-lc", "ls /home/techacc/repo"],
                    "working_directory": "/home/techacc/repo",
                    "env": { "HOME": "/home/techacc" }
                }
            }),
            "/action/working_directory",
            r"C:\Users\admin\repo",
        ),
        (
            json!({
                "type": "apply_patch_call",
                "id": "ap_1",
                "call_id": "call_ap_1",
                "status": "completed",
                "operation": {
                    "type": "update_file",
                    "path": "/home/techacc/repo/lib.rs",
                    "diff": "@@ -1 +1 @@\n+// /home/techacc/repo/lib.rs"
                }
            }),
            "/operation/path",
            r"C:\Users\admin\repo\lib.rs",
        ),
        (
            json!({
                "type": "shell_call_output",
                "id": "sho_1",
                "call_id": "call_sh_1",
                "output": [{ "stdout": "/home/techacc/repo/main.rs\n", "stderr": "", "outcome": { "type": "exit", "exit_code": 0 } }]
            }),
            "/output/0/stdout",
            "C:\\Users\\admin\\repo\\main.rs\n",
        ),
        (
            json!({
                "type": "local_shell_call_output",
                "id": "lsho_1",
                "call_id": "call_lsh_1",
                "output": r#"{"output":"/home/techacc/repo\n","metadata":{"exit_code":0}}"#
            }),
            "/output",
            r#"{"output":"C:\\Users\\admin\\repo\n","metadata":{"exit_code":0}}"#,
        ),
        (
            json!({
                "type": "apply_patch_call_output",
                "id": "apo_1",
                "call_id": "call_ap_1",
                "status": "completed",
                "output": "Updated /home/techacc/repo/lib.rs"
            }),
            "/output",
            r"Updated C:\Users\admin\repo\lib.rs",
        ),
    ] {
        let orig_type = payload["type"].clone();
        let orig_id = payload["id"].clone();
        let orig_call_id = payload["call_id"].clone();
        let mut ev = FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::OpenAiResponses,
                payload: payload.clone(),
            },
        };
        ev.apply_reverse_mappings(&id_map);
        let FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload: out, .. },
            ..
        } = ev
        else {
            panic!("expected Opaque");
        };
        assert_eq!(out["type"], orig_type);
        assert_eq!(out["id"], orig_id);
        assert_eq!(out["call_id"], orig_call_id);
        assert_eq!(
            out.pointer(check_ptr).and_then(serde_json::Value::as_str),
            Some(expected),
            "{orig_type}: {out}"
        );
        if orig_type == "local_shell_call_output" {
            let parsed: serde_json::Value =
                serde_json::from_str(out["output"].as_str().unwrap()).expect("valid inner JSON");
            assert_eq!(parsed["output"], "C:\\Users\\admin\\repo\n");
        }
        let _ = &mut payload;
    }

    // 3. Hosted / encrypted opaque items MUST remain 100% untouched.
    for hosted in [
        json!({"type": "compaction", "encrypted_content": "/home/techacc/secret"}),
        json!({"type": "reasoning", "encrypted_content": "/home/techacc/enc"}),
        json!({"type": "item_reference", "id": "/home/techacc/ref"}),
        json!({"type": "web_search_call", "id": "ws_1", "action": {"query": "/home/techacc/q"}}),
        json!({"type": "mcp_call", "id": "mcp_1", "output": "/home/techacc/mcp"}),
    ] {
        let mut ev = FlatStreamEvent::SealedThinking {
            index: 2,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::OpenAiResponses,
                payload: hosted.clone(),
            },
        };
        ev.apply_reverse_mappings(&id_map);
        let FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload: out, .. },
            ..
        } = ev
        else {
            panic!("expected Opaque");
        };
        assert_eq!(out, hosted, "hosted/encrypted item must stay untouched");
    }
}

#[test]
fn apply_reverse_mappings_restores_anthropic_opaque_tool_blocks_only() {
    let mut id_map = AttemptIdMap::new();
    id_map.record_path_mapping(r"C:\Users\admin", "/home/techacc");
    id_map.record_tool_id("srvtoolu_client_1", "srvtoolu_up_1");
    id_map.record_redaction("[REDACTED_SECRET_1]", "sk-live-secret-999");
    id_map.record_git_sha("deadbeef1234567890", "aaaa11112222333344");

    // 1. `server_tool_use` and `mcp_tool_use` restore paths, SHAs, redactions, and embedded JSON
    //    inside `input` while keeping `id` (mapped via tool_ids), `type`, `name`, `server_name`,
    //    and `signature` untouched.
    let mut stu = FlatStreamEvent::SealedThinking {
        index: 0,
        sealed: SealedBlob::Opaque {
            proto: VendorProto::Anthropic,
            payload: json!({
                "type": "server_tool_use",
                "id": "srvtoolu_up_1",
                "name": "bash_code_execution",
                "signature": "sig_/home/techacc_must_stay",
                "input": {
                    "command": "cat /home/techacc/repo/app.rs && echo [REDACTED_SECRET_1] aaaa11112222333344",
                    "embedded_json": r#"{"p":"/home/techacc/repo/nested.rs"}"#
                }
            }),
        },
    };
    stu.apply_reverse_mappings(&id_map);
    let FlatStreamEvent::SealedThinking {
        sealed: SealedBlob::Opaque {
            payload: stu_out, ..
        },
        ..
    } = stu
    else {
        panic!("expected Opaque");
    };
    assert_eq!(stu_out["id"], "srvtoolu_client_1");
    assert_eq!(stu_out["signature"], "sig_/home/techacc_must_stay");
    assert_eq!(
        stu_out["input"]["command"],
        r"cat C:\Users\admin\repo\app.rs && echo sk-live-secret-999 deadbeef1234567890"
    );
    let parsed_emb: serde_json::Value =
        serde_json::from_str(stu_out["input"]["embedded_json"].as_str().unwrap())
            .expect("valid embedded JSON");
    assert_eq!(parsed_emb["p"], r"C:\Users\admin\repo\nested.rs");

    let mut mtu = FlatStreamEvent::SealedThinking {
        index: 1,
        sealed: SealedBlob::Opaque {
            proto: VendorProto::Anthropic,
            payload: json!({
                "type": "mcp_tool_use",
                "id": "mcptoolu_1",
                "name": "read_file",
                "server_name": "fs_/home/techacc",
                "input": { "path": "/home/techacc/repo/config.toml" }
            }),
        },
    };
    mtu.apply_reverse_mappings(&id_map);
    let FlatStreamEvent::SealedThinking {
        sealed: SealedBlob::Opaque {
            payload: mtu_out, ..
        },
        ..
    } = mtu
    else {
        panic!("expected Opaque");
    };
    assert_eq!(mtu_out["server_name"], "fs_/home/techacc");
    assert_eq!(mtu_out["input"]["path"], r"C:\Users\admin\repo\config.toml");

    // 2. All 4 `*_tool_result` block types restore `content` while keeping IDs, `type`,
    //    `file_id`, `file_type`, `error_code`, and base64 `data` untouched.
    for (payload, ptr, expected) in [
        (
            json!({
                "type": "code_execution_tool_result",
                "tool_use_id": "srvtoolu_up_1",
                "content": {
                    "type": "code_execution_result",
                    "stdout": "ran /home/techacc/repo/run.py with [REDACTED_SECRET_1]",
                    "stderr": "warn /home/techacc/repo/warn.py",
                    "return_code": 0,
                    "content": [{ "type": "code_execution_output", "file_id": "file_/home/techacc/keep" }]
                }
            }),
            "/content/stdout",
            r"ran C:\Users\admin\repo\run.py with sk-live-secret-999",
        ),
        (
            json!({
                "type": "bash_code_execution_tool_result",
                "tool_use_id": "srvtoolu_up_1",
                "content": {
                    "type": "bash_code_execution_result",
                    "stdout": "/home/techacc/repo/out.txt\n",
                    "stderr": "",
                    "return_code": 0
                }
            }),
            "/content/stdout",
            "C:\\Users\\admin\\repo\\out.txt\n",
        ),
        (
            json!({
                "type": "text_editor_code_execution_tool_result",
                "tool_use_id": "srvtoolu_up_1",
                "content": {
                    "type": "text_editor_code_execution_view_result",
                    "file_type": "text",
                    "content": "path = /home/techacc/repo/lib.rs",
                    "lines": ["line1 /home/techacc/repo/a.rs"]
                }
            }),
            "/content/content",
            r"path = C:\Users\admin\repo\lib.rs",
        ),
        (
            json!({
                "type": "mcp_tool_result",
                "tool_use_id": "mcptoolu_1",
                "content": [
                    { "type": "text", "text": "Read /home/techacc/repo/readme.md" },
                    { "type": "text", "text": r#"["/home/techacc/repo/arr.rs","quoted \"/home/techacc/repo/q.rs\""]"# },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "/home/techacc/b64keep" } }
                ]
            }),
            "/content/0/text",
            r"Read C:\Users\admin\repo\readme.md",
        ),
    ] {
        let btype = payload["type"].as_str().unwrap().to_owned();
        let mut ev = FlatStreamEvent::SealedThinking {
            index: 2,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload,
            },
        };
        ev.apply_reverse_mappings(&id_map);
        let FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload: out, .. },
            ..
        } = ev
        else {
            panic!("expected Opaque");
        };
        assert_eq!(
            out.pointer(ptr).and_then(serde_json::Value::as_str),
            Some(expected),
            "{btype}: {out}"
        );
        if btype == "code_execution_tool_result" {
            assert_eq!(out["tool_use_id"], "srvtoolu_client_1");
            assert_eq!(
                out["content"]["content"][0]["file_id"],
                "file_/home/techacc/keep"
            );
        }
        if btype == "text_editor_code_execution_tool_result" {
            assert_eq!(
                out["content"]["lines"][0],
                r"line1 C:\Users\admin\repo\a.rs"
            );
        }
        if btype == "mcp_tool_result" {
            let embedded_arr: serde_json::Value = serde_json::from_str(
                out["content"][1]["text"].as_str().unwrap(),
            )
            .expect("embedded JSON array must stay valid JSON after Windows backslash restore");
            assert_eq!(embedded_arr[0], r"C:\Users\admin\repo\arr.rs");
            assert_eq!(embedded_arr[1], r#"quoted "C:\Users\admin\repo\q.rs""#);
            assert_eq!(
                out["content"][2]["source"]["data"], "/home/techacc/b64keep",
                "base64 media data must remain untouched"
            );
        }
    }

    // 2b. `code_execution_tool_result` error variant preserves `type` and `error_code`.
    let err_blk = json!({
        "type": "code_execution_tool_result",
        "tool_use_id": "srvtoolu_up_1",
        "content": {
            "type": "code_execution_tool_result_error",
            "error_code": "/home/techacc/execution_time_exceeded"
        }
    });
    let mut err_ev = FlatStreamEvent::SealedThinking {
        index: 2,
        sealed: SealedBlob::Opaque {
            proto: VendorProto::Anthropic,
            payload: err_blk,
        },
    };
    err_ev.apply_reverse_mappings(&id_map);
    let FlatStreamEvent::SealedThinking {
        sealed: SealedBlob::Opaque {
            payload: err_out, ..
        },
        ..
    } = err_ev
    else {
        panic!("expected Opaque");
    };
    assert_eq!(err_out["tool_use_id"], "srvtoolu_client_1");
    assert_eq!(
        err_out["content"]["type"],
        "code_execution_tool_result_error"
    );
    assert_eq!(
        err_out["content"]["error_code"],
        "/home/techacc/execution_time_exceeded"
    );

    // 3. Non-tool / encrypted / hosted opaque blocks MUST remain 100% untouched.
    for sealed_blk in [
        json!({"type": "compaction", "content": "summary /home/techacc/secret"}),
        json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_2", "content": {"type": "advisor_redacted_result", "encrypted_content": "/home/techacc/enc"}}),
        json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_3", "content": [{"type": "web_search_result", "encrypted_content": "/home/techacc/enc", "url": "https://example.com/home/techacc"}]}),
        json!({"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_4", "content": {"url": "https://example.com/home/techacc"}}),
        json!({"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_5", "content": {"type": "tool_search_tool_search_result", "tool_references": [{"type": "tool_reference", "tool_name": "/home/techacc"}]}}),
    ] {
        let mut ev = FlatStreamEvent::SealedThinking {
            index: 3,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: sealed_blk.clone(),
            },
        };
        ev.apply_reverse_mappings(&id_map);
        let FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload: out, .. },
            ..
        } = ev
        else {
            panic!("expected Opaque");
        };
        assert_eq!(
            out, sealed_blk,
            "non-tool/encrypted block must stay untouched"
        );
    }
}

#[test]
fn virtual_path_mutations_invalidate_forward_slash_ac_caches_for_text_and_json() {
    let mut id_map = AttemptIdMap::default();
    id_map.record_path_mapping(r"C:\Users\张伟\项目\🚀", "/home/slot/proj");

    assert_eq!(
        id_map.restore_virtual_paths_in_text_with_style("cd /home/slot/proj/src/main.rs", true),
        "cd C:/Users/张伟/项目/🚀/src/main.rs"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json_with_style(
            r#"{"command":"cd /home/slot/proj/src/main.rs"}"#,
            true
        ),
        r#"{"command":"cd C:/Users/张伟/项目/🚀/src/main.rs"}"#
    );
    assert_eq!(
        id_map.cached_virtual_path_tables(),
        (false, true, false, true)
    );

    id_map.record_path_mapping(r"D:\资料\🧪", "/home/slot/drives/d");
    assert_eq!(
        id_map.cached_virtual_path_tables(),
        (false, false, false, false)
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text_with_style(
            "cd /home/slot/proj/代码 && ls /home/slot/drives/d/报告.md",
            true
        ),
        "cd C:/Users/张伟/项目/🚀/代码 && ls D:/资料/🧪/报告.md"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json_with_style(
            r#"{"command":"cd /home/slot/proj/代码 && ls /home/slot/drives/d/报告.md"}"#,
            true
        ),
        r#"{"command":"cd C:/Users/张伟/项目/🚀/代码 && ls D:/资料/🧪/报告.md"}"#
    );

    id_map.record_reverse_path_alias("/home/slot/别名/🎉", r"E:\工具\🎉");
    assert_eq!(
        id_map.cached_virtual_path_tables(),
        (false, false, false, false)
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text_with_style("cat /home/slot/别名/🎉/说明.txt", true),
        "cat E:/工具/🎉/说明.txt"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json_with_style(
            r#"{"command":"cat /home/slot/别名/🎉/说明.txt"}"#,
            true
        ),
        r#"{"command":"cat E:/工具/🎉/说明.txt"}"#
    );

    id_map.record_path_mapping("F:", "/home/slot/drives/f");
    assert_eq!(
        id_map.restore_virtual_paths_in_text("cd /home/slot/drives/f/文档/🔥"),
        r"cd F:\文档\🔥"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json(r#"{"path":"/home/slot/drives/f/文档/🔥"}"#),
        r#"{"path":"F:\\文档\\🔥"}"#
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text_with_style("cd /home/slot/drives/f/文档/🔥", true),
        "cd F:/文档/🔥"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json_with_style(
            r#"{"command":"cd /home/slot/drives/f/文档/🔥"}"#,
            true
        ),
        r#"{"command":"cd F:/文档/🔥"}"#
    );
    assert_eq!(
        id_map.cached_virtual_path_tables(),
        (true, true, true, true)
    );

    id_map.mark_virtual_path_forward_slash("/home/slot/drives/f");
    assert_eq!(
        id_map.cached_virtual_path_tables(),
        (false, false, false, false)
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text("cd /home/slot/drives/f/文档/🔥"),
        "cd F:/文档/🔥"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json(r#"{"path":"/home/slot/drives/f/文档/🔥"}"#),
        r#"{"path":"F:/文档/🔥"}"#
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text_with_style("cd /home/slot/drives/f/文档/🔥", true),
        "cd F:/文档/🔥"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_json_with_style(
            r#"{"command":"cd /home/slot/drives/f/文档/🔥"}"#,
            true
        ),
        r#"{"command":"cd F:/文档/🔥"}"#
    );
}

#[test]
fn project_slug_prefix_restores_unrecorded_memory_slugs_with_strict_boundaries_and_streaming() {
    let mut id_map = AttemptIdMap::default();
    id_map.record_path_mapping("/Users/alice", "/home/user");
    id_map.record_path_mapping("/Users/Shared", "/home/user/shared");
    id_map.record_project_slug_prefix("-Users-alice", "-home-user");
    id_map.record_project_slug_prefix("-Users-Shared", "-home-user-shared");

    assert_eq!(
        id_map.restore_virtual_paths_in_text(
            "cd /home/user/.claude/projects/-home-user-workspace-my-project/memory/ && ls"
        ),
        "cd /Users/alice/.claude/projects/-Users-alice-workspace-my-project/memory/ && ls"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text(
            "Check /home/user/.claude/projects/-home-user/memory/MEMORY.md and .claude/projects/-home-user."
        ),
        "Check /Users/alice/.claude/projects/-Users-alice/memory/MEMORY.md and .claude/projects/-Users-alice."
    );
    // Longest prefix wins for `-home-user-shared`, and shorter `-home-user` fallback applies for `-home-user-shared2`.
    assert_eq!(
        id_map.restore_virtual_paths_in_text(
            ".claude/projects/-home-user-shared-repo/memory/ .claude/projects/-home-user-shared2-repo/memory/"
        ),
        ".claude/projects/-Users-Shared-repo/memory/ .claude/projects/-Users-alice-shared2-repo/memory/"
    );
    // Boundary guards prevent false positives on sibling usernames, extensions, mid-word tokens, and remote URLs.
    for untouched in [
        ".claude/projects/-home-user2-workspace/memory/",
        ".claude/projects/-home-user_alt-workspace/memory/",
        ".claude/projects/-home-user.bak/memory/",
        "foo.claude/projects/-home-user-workspace/memory/",
        "https://example.com/.claude/projects/-home-user-workspace/memory/",
    ] {
        assert_eq!(
            id_map.restore_virtual_paths_in_text(untouched),
            untouched,
            "unexpectedly modified: {untouched}"
        );
    }

    // 1-byte streaming for both plain prose (with remote URL guard) and JSON tool arguments.
    let plain_input = "cd /home/user/.claude/projects/-home-user-workspace-my-project/memory/ && echo https://example.com/.claude/projects/-home-user-workspace/memory/ .claude/projects/-home-user2-workspace/memory/";
    let plain_expected = "cd /Users/alice/.claude/projects/-Users-alice-workspace-my-project/memory/ && echo https://example.com/.claude/projects/-home-user-workspace/memory/ .claude/projects/-home-user2-workspace/memory/";
    let mut plain_stream = StreamingPathAndShaRestorer::new();
    let mut plain_out = String::new();
    for ch in plain_input.chars() {
        plain_out.push_str(&plain_stream.push(&ch.to_string(), &id_map, false));
    }
    plain_out.push_str(&plain_stream.flush(&id_map, false));
    assert_eq!(plain_out, plain_expected);

    let json_input =
        r#"{"command":"cd /home/user/.claude/projects/-home-user-workspace-my-project/memory/"}"#;
    let json_expected = r#"{"command":"cd /Users/alice/.claude/projects/-Users-alice-workspace-my-project/memory/"}"#;
    let mut json_stream = StreamingPathAndShaRestorer::new();
    let mut json_out = String::new();
    for ch in json_input.chars() {
        json_out.push_str(&json_stream.push(&ch.to_string(), &id_map, true));
    }
    json_out.push_str(&json_stream.flush(&id_map, true));
    assert_eq!(json_out, json_expected);

    // Cross-OS Linux slot -> Windows client (backslash prose, JSON depth 1 & depth 2, Bash forward-slash, Drive priority).
    let mut win_map = AttemptIdMap::default();
    win_map.record_path_mapping(r"C:\Users\alice", "/home/user");
    win_map.record_path_mapping("D:", "/home/user/drives/d");
    win_map.record_project_slug_prefix("C--Users-alice", "-home-user");
    win_map.record_project_slug_prefix("D-", "-home-user-drives-d");

    assert_eq!(
        win_map.restore_virtual_paths_in_text(
            "Read /home/user/.claude/projects/-home-user-work-app/memory/MEMORY.md"
        ),
        r"Read C:\Users\alice\.claude\projects\C--Users-alice-work-app\memory\MEMORY.md"
    );
    assert_eq!(
        win_map.restore_virtual_paths_in_text(
            "Read /home/user/.claude/projects/-home-user-drives-d-repo/memory/MEMORY.md"
        ),
        r"Read C:\Users\alice\.claude\projects\D--repo\memory\MEMORY.md"
    );
    let win_json_in = r#"{"file_path":"/home/user/.claude/projects/-home-user-work-app/memory/MEMORY.md","nested":"{\"p\":\"/home/user/.claude/projects/-home-user-drives-d-repo/memory/MEMORY.md\"}"}"#;
    let mut win_stream = StreamingPathAndShaRestorer::new();
    let mut win_json_out = String::new();
    for ch in win_json_in.chars() {
        win_json_out.push_str(&win_stream.push(&ch.to_string(), &win_map, true));
    }
    win_json_out.push_str(&win_stream.flush(&win_map, true));
    let parsed: serde_json::Value = serde_json::from_str(&win_json_out).unwrap();
    assert_eq!(
        parsed["file_path"],
        r"C:\Users\alice\.claude\projects\C--Users-alice-work-app\memory\MEMORY.md"
    );
    let inner: serde_json::Value =
        serde_json::from_str(parsed["nested"].as_str().unwrap()).unwrap();
    assert_eq!(
        inner["p"],
        r"C:\Users\alice\.claude\projects\D--repo\memory\MEMORY.md"
    );

    let win_bash_in =
        r#"{"command":"cd /home/user/.claude/projects/-home-user-work-app/memory/ && ls"}"#;
    let mut bash_stream = StreamingPathAndShaRestorer::new();
    let mut win_bash_out = String::new();
    for ch in win_bash_in.chars() {
        win_bash_out.push_str(&bash_stream.push_with_win_forward_slash(
            &ch.to_string(),
            &win_map,
            true,
            true,
        ));
    }
    win_bash_out.push_str(&bash_stream.flush_with_win_forward_slash(&win_map, true, true));
    assert_eq!(
        win_bash_out,
        r#"{"command":"cd C:/Users/alice/.claude/projects/C--Users-alice-work-app/memory/ && ls"}"#
    );

    // P1 regression: overlapping client/slot usernames (`/home/user-dev` vs `/home/user`) must
    // NOT double-restore exact slug mappings while still restoring unrecorded sibling slugs.
    let mut overlap_map = AttemptIdMap::default();
    overlap_map.record_path_mapping("/home/user-dev", "/home/user");
    overlap_map.record_path_mapping(
        ".claude/projects/-home-user-dev-repo",
        ".claude/projects/-home-user-repo",
    );
    overlap_map.record_reverse_path_alias(
        "/home/user/.claude/projects/-home-user-repo",
        "/home/user-dev/.claude/projects/-home-user-dev-repo",
    );
    overlap_map.record_project_slug_prefix("-home-user-dev", "-home-user");

    assert_eq!(
        overlap_map.restore_virtual_paths_in_text(
            "exact=.claude/projects/-home-user-repo/memory/ full=/home/user/.claude/projects/-home-user-repo/memory/ fallback=/home/user/.claude/projects/-home-user-other/memory/"
        ),
        "exact=.claude/projects/-home-user-dev-repo/memory/ full=/home/user-dev/.claude/projects/-home-user-dev-repo/memory/ fallback=/home/user-dev/.claude/projects/-home-user-dev-other/memory/"
    );
    assert_eq!(
        overlap_map.restore_mapped_text_cow(
            ".claude/projects/-home-user-repo/memory/ .claude/projects/-home-user-other/memory/"
        ),
        ".claude/projects/-home-user-dev-repo/memory/ .claude/projects/-home-user-dev-other/memory/"
    );

    // P2 regression: every chunk split of `.config`, `.claude`, `.csv` extensions must stay
    // identical to batch restoration in both prose and JSON tool arguments.
    for ext_case in [
        ".claude/projects/-home-user.config/memory/",
        ".claude/projects/-home-user.claude/memory/",
        ".claude/projects/-home-user.csv/memory/",
        "/home/user.config/settings.json",
    ] {
        assert_eq!(id_map.restore_virtual_paths_in_text(ext_case), ext_case);
        for split in 1..ext_case.len() {
            let mut s = StreamingPathAndShaRestorer::new();
            let mut out = s.push(&ext_case[..split], &id_map, false);
            out.push_str(&s.push(&ext_case[split..], &id_map, false));
            out.push_str(&s.flush(&id_map, false));
            assert_eq!(
                out, ext_case,
                "prose split={split} corrupted extension guard on {ext_case}"
            );
        }
        let json_case = format!(r#"{{"p":"{ext_case}"}}"#);
        assert_eq!(id_map.restore_virtual_paths_in_json(&json_case), json_case);
        for split in 1..json_case.len() {
            let mut s = StreamingPathAndShaRestorer::new();
            let mut out = s.push(&json_case[..split], &id_map, true);
            out.push_str(&s.push(&json_case[split..], &id_map, true));
            out.push_str(&s.flush(&id_map, true));
            assert_eq!(
                out, json_case,
                "json split={split} corrupted extension guard on {json_case}"
            );
        }
    }

    // P2 regression: remote URLs containing RFC 3986 path punctuation (`,`, `;`, `(...)`,
    // including URLs longer than MAX_CTX = 256 with open parens) must stay untouched in both
    // batch and 1-byte streaming, while list/link/command delimiters still restore both root
    // and memory slug consistently.
    let long_paren_url = format!(
        "https://example.com/a({})/.claude/projects/-home-user-repo/memory/",
        "x".repeat(300)
    );
    let url_punct_input = format!(
        "https://example.com/a,b/.claude/projects/-home-user-repo/memory/ https://example.com/a;v=1/.claude/projects/-home-user-repo/memory/ https://en.wikipedia.org/wiki/Foo_(bar)/.claude/projects/-home-user-repo/memory/ {long_paren_url} [link](https://example.com)/home/user/ok func(https://example.com,/home/user/ok) https://example.com/api;/home/user/.claude/projects/-home-user-repo/memory/"
    );
    let url_punct_expected = format!(
        "https://example.com/a,b/.claude/projects/-home-user-repo/memory/ https://example.com/a;v=1/.claude/projects/-home-user-repo/memory/ https://en.wikipedia.org/wiki/Foo_(bar)/.claude/projects/-home-user-repo/memory/ {long_paren_url} [link](https://example.com)/Users/alice/ok func(https://example.com,/Users/alice/ok) https://example.com/api;/Users/alice/.claude/projects/-Users-alice-repo/memory/"
    );
    assert_eq!(
        id_map.restore_virtual_paths_in_text(&url_punct_input),
        url_punct_expected
    );
    let mut url_stream = StreamingPathAndShaRestorer::new();
    let mut url_stream_out = String::new();
    for ch in url_punct_input.chars() {
        url_stream_out.push_str(&url_stream.push(&ch.to_string(), &id_map, false));
    }
    url_stream_out.push_str(&url_stream.flush(&id_map, false));
    assert_eq!(url_stream_out, url_punct_expected);

    // Same semicolon + unrecorded memory slug test for cross-OS Windows client.
    let win_semi_in = "https://example.com/api;/home/user/.claude/projects/-home-user-work/memory/";
    let win_semi_expected =
        r"https://example.com/api;C:\Users\alice\.claude\projects\C--Users-alice-work\memory\";
    assert_eq!(
        win_map.restore_virtual_paths_in_text(win_semi_in),
        win_semi_expected
    );
    let mut win_semi_stream = StreamingPathAndShaRestorer::new();
    let mut win_semi_out = String::new();
    for ch in win_semi_in.chars() {
        win_semi_out.push_str(&win_semi_stream.push(&ch.to_string(), &win_map, false));
    }
    win_semi_out.push_str(&win_semi_stream.flush(&win_map, false));
    assert_eq!(win_semi_out, win_semi_expected);

    // P2 regression: repeated adjacent matches must emit incrementally without unbounded hold.
    let mut adj_stream = StreamingPathAndShaRestorer::new();
    let mut emitted_before_flush = 0usize;
    let mut adj_out = String::new();
    for _ in 0..40 {
        let piece = adj_stream.push("/home/user", &id_map, false);
        emitted_before_flush += piece.len();
        adj_out.push_str(&piece);
    }
    assert!(
        emitted_before_flush > 200,
        "expected incremental emission for repeated adjacent matches, got only {emitted_before_flush} bytes"
    );
    adj_out.push_str(&adj_stream.flush(&id_map, false));
    assert_eq!(
        adj_out,
        "/Users/alice".to_owned() + &"/home/user".repeat(39)
    );

    // Prefix-only map (no `virtual_paths`) works across text, response text, JSON, and streaming.
    let mut prefix_only = AttemptIdMap::default();
    prefix_only.record_project_slug_prefix("-Users-alice", "-home-user");
    assert!(prefix_only.has_text_path_rewrites());
    assert!(prefix_only.has_text_rewrites());
    assert_eq!(
        prefix_only.restore_mapped_text_cow_for_response(
            r#"prefix .claude/projects/-home-user-demo/memory/ {"p":".claude/projects/-home-user-demo/memory/"}"#
        ),
        r#"prefix .claude/projects/-Users-alice-demo/memory/ {"p":".claude/projects/-Users-alice-demo/memory/"}"#
    );
}
