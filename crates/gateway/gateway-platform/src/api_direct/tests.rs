use super::gemini::wrap_gemini_function_response_object;
use super::*;
use gateway_ir::{
    CacheControlMark, FlatItem, FlatResultCollector, FlatToolDef, NormalizedFlatRequest,
    RoutingFacts, TargetChannel, WireProtocol,
};
use std::sync::Arc;

#[test]
fn openai_builders_translate_effort_parallelism_search_and_schema() {
    use crate::codex_oauth::CodexOAuthBuilder;
    use gateway_proto::wire::{
        InboundParser, anthropic::AnthropicWireParser, openai_chat::OpenAiChatWireParser,
    };
    let raw = json!({"model":"gpt-5.4","max_tokens":128,"messages":[{"role":"user","content":"test"}],
       "tools":[{"name":"ping","input_schema":{"type":"object"}},{"type":"web_search_20260209","name":"web_search"}],
       "tool_choice":{"type":"auto","disable_parallel_tool_use":true},
       "output_config":{"effort":"max","format":{"type":"json_schema","schema":{"type":"object"}}}});
    let req = AnthropicWireParser
        .parse_normalized(&serde_json::to_vec(&raw).unwrap(), &HeaderMap::new())
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    for (wire, mode) in [
        (
            WireProtocol::OpenAiChat,
            OpenAiDirectWireMode::ChatCompletions,
        ),
        (
            WireProtocol::OpenAiResponses,
            OpenAiDirectWireMode::Responses,
        ),
    ] {
        let out = OpenAiApiDirectBuilder::new(mode)
            .fill(
                &draft,
                &SlotContext::new(TargetChannel::ApiDirect(wire), "test"),
            )
            .unwrap();
        let val = serde_json::to_value(out.payload).unwrap();
        if wire == WireProtocol::OpenAiChat {
            assert!(val["reasoning_effort"] == "xhigh" && val["parallel_tool_calls"] == false);
        } else {
            assert!(
                val["reasoning"]["effort"] == "xhigh"
                    && val["text"]["format"]["name"] == "response"
            );
        }
    }
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "test");
    let out = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap();
    let val = &out.transport_envelope.unwrap()["body"];
    assert!(
        val["text"]["format"]["name"] == "response"
            && val["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["type"] == "web_search")
    );
    let raw = json!({"model":"gpt-5","reasoning_effort":"minimal","messages":[{"role":"user","content":"test"}]});
    let req = OpenAiChatWireParser
        .parse_normalized(&serde_json::to_vec(&raw).unwrap(), &HeaderMap::new())
        .unwrap();
    let out = CodexOAuthBuilder::new()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    let val = &out.transport_envelope.unwrap()["body"];
    assert!(val["reasoning"]["effort"] == "minimal");
}

#[test]
fn openai_api_direct_chat_preserves_wire_specific_fields() {
    use gateway_proto::wire::{InboundParser, openai_chat::OpenAiChatWireParser};

    let body = json!({
        "model": "gpt-5.4",
        "stream": true,
        "max_completion_tokens": 32000,
        "prompt_cache_key": "cache-key-123",
        "store": false,
        "messages": [{"role": "user", "content": "hello"}]
    });
    let request = OpenAiChatWireParser
        .parse_normalized(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(request));
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
        "ep-chat",
    );
    let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
        .fill(&draft, &ctx)
        .unwrap();
    let value = serde_json::to_value(&out.payload).unwrap();

    assert_eq!(value["max_completion_tokens"], json!(32000));
    assert!(value.get("max_tokens").is_none());
    assert_eq!(value["prompt_cache_key"], json!("cache-key-123"));
    assert_eq!(value["store"], json!(false));
}

#[test]
fn openai_api_direct_chat_enforces_iron_rule_4_tool_split_no_empty_user_and_preserves_sampling() {
    let mut req_tool_only =
        NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Anthropic, "gpt-4.1", false));
    req_tool_only
        .directives
        .push(SystemDirective::custom_leading("Custom system prompt."));
    req_tool_only.items = vec![
        FlatItem::user_text(0, "Run ls"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_1".to_owned(),
                name: "bash".to_owned(),
                args_json: "{\"cmd\":\"ls\"}".to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_1".to_owned(),
                tool_name: Some("bash".to_owned()),
                output_text: "Cargo.toml".to_owned(),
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
    req_tool_only.params.temperature = Some(0.35);
    req_tool_only.params.top_p = Some(0.85);
    req_tool_only.params.max_tokens = Some(2048);
    req_tool_only.params.response_format = Some(json!({"type": "json_object"}));
    req_tool_only.after_parse();

    let builder = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions);
    let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::OpenAiChat), "ep-1");
    let out_only = builder
        .fill(&AttemptDraft::from_shared(Arc::new(req_tool_only)), &ctx)
        .unwrap();

    let raw_only = serde_json::to_value(&out_only.payload).unwrap();
    assert_eq!(raw_only["temperature"], json!(0.35));
    assert_eq!(raw_only["top_p"], json!(0.85));
    assert_eq!(raw_only["max_tokens"], json!(2048));
    assert_eq!(raw_only["stream"], json!(false));
    assert_eq!(raw_only["response_format"]["type"], "json_object");
    assert!(
        raw_only.get("stream_options").is_none(),
        "non-streaming ChatCompletions must omit stream_options"
    );

    let msgs_only = raw_only["messages"].as_array().unwrap();
    assert_eq!(msgs_only.len(), 4);
    assert_eq!(msgs_only[0]["role"], "system");
    assert_eq!(msgs_only[3]["role"], "tool");
    assert_eq!(msgs_only[3]["tool_call_id"], "toolu_1");
    assert_eq!(msgs_only[3]["content"], "Cargo.toml");
    assert!(msgs_only[3].get("name").is_none());

    let mut req_mixed =
        NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Anthropic, "gpt-4.1", true));
    req_mixed.items = vec![
        FlatItem::user_text(0, "Run pwd"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_2".to_owned(),
                name: "pwd".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_2".to_owned(),
                tool_name: Some("pwd".to_owned()),
                output_text: "/home/dev".to_owned(),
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
        FlatItem::user_text(2, "Now list subdirectories."),
    ];
    req_mixed.after_parse();

    let out_mixed = builder
        .fill(&AttemptDraft::from_shared(Arc::new(req_mixed)), &ctx)
        .unwrap();
    let raw_mixed = serde_json::to_value(&out_mixed.payload).unwrap();
    assert_eq!(raw_mixed["stream"], json!(true));
    assert_eq!(
        raw_mixed["stream_options"],
        json!({"include_usage": true}),
        "streaming ChatCompletions must request include_usage so upstream emits usage chunk"
    );
    let msgs_mixed = raw_mixed["messages"].as_array().unwrap();
    assert_eq!(msgs_mixed.len(), 4);
    assert_eq!(msgs_mixed[2]["role"], "tool");
    assert_eq!(msgs_mixed[3]["role"], "user");
    assert_eq!(msgs_mixed[3]["content"], "Now list subdirectories.");
}

#[test]
fn gemini_direct_tool_error_keeps_json_fields() {
    let text = r#"{"code":7,"detail":{"reason":"failed"}}"#;
    assert_eq!(
        wrap_gemini_function_response_object(text, true),
        json!({"code":7,"detail":{"reason":"failed"},"is_error":true})
    );
    assert_eq!(
        wrap_gemini_function_response_object(text, false),
        json!({"code":7,"detail":{"reason":"failed"}})
    );
    let error = json!({"error":{"code":7},"value":0});
    assert_eq!(
        wrap_gemini_function_response_object(&error.to_string(), true),
        error
    );
}

#[test]
fn openai_api_direct_responses_chat_directives_follow_wire_order() {
    use gateway_proto::wire::{InboundParser, openai_chat::OpenAiChatWireParser};

    let raw = serde_json::to_vec(&json!({"model":"gpt-5.4", "messages":[
        {"role":"developer","content":"A"},
        {"role":"system","content":"B"},
        {"role":"developer","content":"C"},
        {"role":"user","content":"start"},
        {"role":"assistant","content":"ready"},
        {"role":"system","content":"D"},
        {"role":"user","content":"go"}
    ]}))
    .unwrap();
    let mut req = OpenAiChatWireParser.parse(&raw, &HeaderMap::new()).unwrap();
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        "ep",
    );
    let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
        .with_instructions_kept(crate::codex_oauth::should_keep_responses_instructions(
            &draft,
        ))
        .fill(&draft, &ctx)
        .unwrap();
    let body = serde_json::to_value(out.payload).unwrap();
    assert_eq!(body["instructions"], "A\n\nB\n\nC");
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[2]["role"], "developer");
    assert_eq!(input[2]["content"][0]["text"], "D");
    assert_eq!(input[3]["content"][0]["text"], "go");
}

#[test]
fn openai_api_direct_responses_native_directives_stay_in_input() {
    use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};

    for instructions in [Some("top"), None] {
        let mut body = json!({"model":"gpt-5.4", "store":false, "input":[
            {"role":"developer","content":"A"},
            {"role":"system","content":"B"},
            {"role":"developer","content":"C"},
            {"role":"user","content":"go"}
        ]});
        if let Some(top) = instructions {
            body["instructions"] = json!(top);
        }
        let mut req = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
            .unwrap();
        req.after_parse();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            "ep",
        );
        let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
            .with_instructions_kept(crate::codex_oauth::should_keep_responses_instructions(
                &draft,
            ))
            .fill(&draft, &ctx)
            .unwrap();
        let wire = serde_json::to_value(out.payload).unwrap();
        assert!(wire.get("responses_has_instructions").is_none());
        assert!(wire.get("instructions_kept").is_none());
        assert_eq!(wire.get("instructions"), body.get("instructions"));
        let input = wire["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        for (item, text) in input.iter().zip(["A", "B", "C", "go"]) {
            assert_eq!(item["content"][0]["text"], text);
        }
    }

    let multi_dev = json!({"model":"gpt-5.4","store":false,"input":[
        {"role":"developer","content":"A"},
        {"role":"developer","content":"B"},
        {"role":"user","content":"C"}
    ]});
    let mut req = OpenAiResponsesWireParser
        .parse(&serde_json::to_vec(&multi_dev).unwrap(), &HeaderMap::new())
        .unwrap();
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        "ep",
    );
    let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
        .with_instructions_kept(crate::codex_oauth::should_keep_responses_instructions(
            &draft,
        ))
        .fill(&draft, &ctx)
        .unwrap();
    let wire = serde_json::to_value(out.payload).unwrap();
    assert!(wire.get("instructions").is_none());
    let input = wire["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[0]["content"][0]["text"], "A");
    assert_eq!(input[1]["role"], "developer");
    assert_eq!(input[1]["content"][0]["text"], "B");
    assert_eq!(input[2]["role"], "user");
    assert_eq!(input[2]["content"][0]["text"], "C");
}

#[test]
fn openai_api_direct_responses_preserves_store_temperature_max_output_tokens_and_stream() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gpt-5.2",
        false,
    ));
    req.directives
        .push(SystemDirective::custom_leading("Keep exact formatting."));
    req.items.push(FlatItem::user_text(0, "Ping"));
    req.params.temperature = Some(0.2);
    req.params.max_tokens = Some(1024);
    req.passthrough
        .extra_fields
        .insert("store".to_owned(), json!(true));
    req.after_parse();

    let builder = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses);
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        "ep-resp",
    );
    let out = builder
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    let raw = serde_json::to_value(&out.payload).unwrap();

    assert_eq!(out.endpoint_path.as_str(), "/v1/responses");
    assert_eq!(raw["temperature"], json!(0.2));
    assert_eq!(raw["max_output_tokens"], json!(1024));
    assert_eq!(raw["store"], json!(true));
    assert_eq!(raw["stream"], json!(false));
}

fn openai_chat_cache_fields_draft() -> AttemptDraft {
    use gateway_proto::wire::{InboundParser, openai_chat::OpenAiChatWireParser};

    let raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": "hello"}],
        "prompt_cache_key": "caller-key",
        "store": false,
    }))
    .unwrap();
    let mut req = OpenAiChatWireParser.parse(&raw, &HeaderMap::new()).unwrap();
    req.after_parse();
    AttemptDraft::from_shared(Arc::new(req))
}

#[test]
fn openai_api_direct_chat_isolates_prompt_cache_key_after_slot_switch() {
    let draft = openai_chat_cache_fields_draft();
    let builder = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions);

    let mut switched_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
        "slot-switched",
    );
    switched_ctx.slot_switched = true;
    let switched = builder.fill(&draft, &switched_ctx).unwrap();
    let switched_wire = serde_json::to_value(switched.payload).unwrap();
    assert_eq!(
        switched_wire["prompt_cache_key"], "slot-switched:caller-key",
        "Chat must isolate prompt_cache_key after a slot switch"
    );
    assert_eq!(switched_wire["store"], false);
}

#[test]
fn openai_api_direct_chat_isolates_prompt_cache_key_after_session_purification() {
    let draft = openai_chat_cache_fields_draft();
    let builder = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions);
    let mut purified_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
        "slot-purified",
    );
    purified_ctx.session_purified = true;
    let purified = builder.fill(&draft, &purified_ctx).unwrap();
    let purified_wire = serde_json::to_value(purified.payload).unwrap();
    assert_eq!(
        purified_wire["prompt_cache_key"], "slot-purified:caller-key",
        "Chat must isolate prompt_cache_key after session purification"
    );
}

#[test]
fn openai_responses_fields_do_not_leak_when_a_shared_builder_emits_chat() {
    use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};

    let raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "input": [{"role": "user", "content": "hello"}],
        "prompt_cache_key": "responses-key",
        "store": false,
    }))
    .unwrap();
    let mut req = OpenAiResponsesWireParser
        .parse(&raw, &HeaderMap::new())
        .unwrap();
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
        "slot-chat",
    );

    let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
        .fill(&draft, &ctx)
        .unwrap();
    let wire = serde_json::to_value(out.payload).unwrap();
    assert!(
        wire.get("store").is_none(),
        "Responses-only store must not be sent to a Chat-only upstream"
    );
    assert!(
        wire.get("prompt_cache_key").is_none(),
        "Responses-only prompt_cache_key must not be sent to a Chat-only upstream"
    );
}

#[test]
fn anthropic_and_gemini_api_direct_builders_preserve_custom_system_cap_cache_and_map_models() {
    let mut anth_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "sonnet-alias",
        true,
    ));
    for i in 0..6 {
        let mut dir = SystemDirective::custom_leading(format!("Custom rule #{i}"));
        dir.cache_control = Some(CacheControlMark::ephemeral(CacheTtl::FiveMin));
        anth_req.directives.push(dir);
    }
    anth_req.items = vec![
        FlatItem::user_text(0, "Hello"),
        FlatItem::assistant_text(1, "Completed OpenAI turn"),
    ];
    anth_req.after_parse();

    let mut model_map = BTreeMap::new();
    model_map.insert("sonnet-alias".to_owned(), "claude-sonnet-4-6".to_owned());
    let anth_builder = AnthropicApiDirectBuilder::with_model_map(model_map);
    let anth_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
    let anth_out = anth_builder
        .fill(&AttemptDraft::from_shared(Arc::new(anth_req)), &anth_ctx)
        .unwrap();
    let anth_json = serde_json::to_value(&anth_out.payload).unwrap();

    assert_eq!(anth_json["model"], "claude-sonnet-4-6");
    let sys_arr = anth_json["system"].as_array().unwrap();
    assert_eq!(sys_arr.len(), 6);
    assert_eq!(sys_arr[0]["text"], "Custom rule #0");
    let sys0 = sys_arr[0]["text"].as_str().unwrap();
    assert!(!sys0.contains("You are Claude Code"));
    let cache_count = sys_arr
        .iter()
        .filter(|b| b.get("cache_control").is_some())
        .count();
    assert_eq!(cache_count, 4);
    assert_eq!(
        anth_json["messages"].as_array().unwrap().last().unwrap()["role"],
        "user"
    );

    let mut gem_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "models/gemini-2.5-pro",
        true,
    ));
    gem_req.directives.push(SystemDirective::custom_leading(
        "x-anthropic-billing-header: cc_version=2.1.81\nOriginal OpenCode persona.",
    ));
    gem_req.items = vec![
        FlatItem::user_text(0, "Check git"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_g1".to_owned(),
                name: "git_status".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "call_g1".to_owned(),
                tool_name: None,
                output_text: "clean working tree".to_owned(),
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
    gem_req.tools.push(FlatToolDef::function(
        "git_status",
        Some("Check status".to_owned()),
        json!({"type": "object"}),
    ));
    gem_req.after_parse();

    let gem_builder = GeminiApiDirectBuilder::new();
    let gem_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem");
    let gem_out = gem_builder
        .fill(&AttemptDraft::from_shared(Arc::new(gem_req)), &gem_ctx)
        .unwrap();
    let gem_json = serde_json::to_value(&gem_out.payload).unwrap();

    assert_eq!(
        gem_out.endpoint_path.as_str(),
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert!(gem_out.transport_envelope.is_none());
    assert_eq!(
        gem_json["systemInstruction"]["parts"][0]["text"],
        "x-anthropic-billing-header: cc_version=2.1.81\nOriginal OpenCode persona."
    );
    assert!(gem_json.get("system_prompt_mode").is_none());
    let fr = &gem_json["contents"][2]["parts"][0]["functionResponse"];
    assert_eq!(fr["name"], "git_status");
    assert_eq!(fr["response"], json!({"result": "clean working tree"}));
}

#[test]
fn openai_chat_decoder_handles_fenced_think_tags_interleaved_tool_calls_and_cached_usage() {
    let mut dec = OpenAiChatUpstreamEventDecoder::new();
    let mut events = Vec::new();

    let chunks = [
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "  <th"}}]}).to_string(),
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"content": "ink>Use `</think>` or\n```\n</think>\n```\ncarefully.</thi"}}]}).to_string(),
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"content": "nk>\r\nVisible answer."}}]}).to_string(),
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_a", "function": {"name": "read", "arguments": "{\"p\":"}}]}}]}).to_string(),
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "id": "call_b", "function": {"name": "ls", "arguments": "{\"d\":"}}]}}]}).to_string(),
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"a.rs\"}"}}]}}]}).to_string(),
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "function": {"arguments": "\".\"}"}}]}}]}).to_string(),
        json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}).to_string(),
        json!({
            "id": "chatcmpl-1",
            "model": "deepseek-r1",
            "choices": [],
            "usage": {
                "prompt_tokens": 1000,
                "prompt_tokens_details": {"cached_tokens": 600},
                "completion_tokens": 120,
                "completion_tokens_details": {"reasoning_tokens": 70}
            }
        })
        .to_string(),
        "[DONE]".to_owned(),
    ];

    for c in &chunks {
        dec.decode_chunk(None, c, &mut events).unwrap();
    }
    dec.finish(&mut events).unwrap();

    let usage_pos = events
        .iter()
        .position(|e| matches!(e, FlatStreamEvent::Usage(_)))
        .expect("expected Usage event");
    let stop_pos = events
        .iter()
        .position(|e| matches!(e, FlatStreamEvent::Stop { .. }))
        .expect("expected Stop event");
    assert!(
        usage_pos < stop_pos,
        "Usage (pos {usage_pos}) must precede Stop (pos {stop_pos})"
    );

    use bytes::BytesMut;
    use gateway_proto::wire::ClientStreamEncoder;
    use gateway_proto::wire::anthropic::AnthropicStreamEncoder;
    use gateway_proto::wire::openai_chat::OpenAiChatStreamEncoder;

    let mut anth_enc = AnthropicStreamEncoder::new();
    let mut anth_out = BytesMut::new();
    let mut chat_enc = OpenAiChatStreamEncoder::new();
    let mut chat_out = BytesMut::new();
    for ev in &events {
        anth_enc.encode(ev.clone(), &mut anth_out).unwrap();
        chat_enc.encode(ev.clone(), &mut chat_out).unwrap();
    }
    anth_enc.finish(&mut anth_out).unwrap();
    chat_enc.finish(&mut chat_out).unwrap();

    let anth_sse = std::str::from_utf8(&anth_out).unwrap();
    assert!(
        anth_sse.contains("\"input_tokens\":400")
            && anth_sse.contains("\"cache_read_input_tokens\":600")
            && anth_sse.contains("\"output_tokens\":120"),
        "AnthropicStreamEncoder must receive trailing Chat usage before Stop: {anth_sse}"
    );
    let chat_sse = std::str::from_utf8(&chat_out).unwrap();
    assert!(
        chat_sse.contains("\"prompt_tokens\":1000")
            && chat_sse.contains("\"completion_tokens\":120")
            && chat_sse.ends_with("data: [DONE]\n\n"),
        "OpenAiChatStreamEncoder must receive trailing Chat usage before Stop: {chat_sse}"
    );

    let mut collector = FlatResultCollector::new();
    collector.extend_events(events);
    let collected = collector.finish().unwrap();
    assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
    assert_eq!(collected.usage.input_tokens, Some(400));
    assert_eq!(collected.usage.cache_read_input_tokens, Some(600));
    assert_eq!(collected.usage.output_tokens, Some(120));
    assert_eq!(collected.usage.reasoning_tokens, Some(70));

    assert_eq!(collected.blocks.len(), 4);
    assert_eq!(
        collected.blocks[0],
        FlatBlock::Thinking {
            text: Some("Use `</think>` or\n```\n</think>\n```\ncarefully.".to_owned()),
            signature: None,
            sealed: None,
        }
    );
    assert_eq!(collected.blocks[1], FlatBlock::text("Visible answer."));
    assert_eq!(
        collected.blocks[2],
        FlatBlock::ToolCall {
            call_id: "call_a".to_owned(),
            name: "read".to_owned(),
            args_json: "{\"p\":\"a.rs\"}".to_owned(),
            signature: None,
        }
    );
    assert_eq!(
        collected.blocks[3],
        FlatBlock::ToolCall {
            call_id: "call_b".to_owned(),
            name: "ls".to_owned(),
            args_json: "{\"d\":\".\"}".to_owned(),
            signature: None,
        }
    );
}

#[test]
fn api_direct_preserves_anthropic_opaque_and_handles_text_media_safely_across_protocols() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        false,
    ));
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Document,
            media_type: CompactString::const_new("text/plain"),
            source: MediaSource::Text {
                data: "plain text doc body".to_owned(),
            },
            detail: None,
            filename: Some("notes.txt".to_owned()),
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
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "compaction",
                    "content": "DIRECT_COMPACTION_SUMMARY"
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
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::OpenAiResponses,
                payload: json!({ "type": "compaction", "encrypted_content": "foreign" }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem::assistant_text(1, "Ack."));
    req.after_parse();
    let shared = Arc::new(req);

    let ant_out = AnthropicApiDirectBuilder::new()
        .fill(
            &AttemptDraft::from_shared(Arc::clone(&shared)),
            &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-ant"),
        )
        .unwrap();
    assert_eq!(
        ant_out.payload.messages[0]["content"][0]["type"],
        "document"
    );
    assert_eq!(
        ant_out.payload.messages[0]["content"][0]["source"],
        json!({
            "type": "text",
            "media_type": "text/plain",
            "data": "plain text doc body"
        })
    );
    let asst_blocks = ant_out.payload.messages[1]["content"].as_array().unwrap();
    assert!(
        asst_blocks
            .iter()
            .any(|b| { b["type"] == "compaction" && b["content"] == "DIRECT_COMPACTION_SUMMARY" })
    );
    assert!(
        !asst_blocks
            .iter()
            .any(|b| b.get("encrypted_content").is_some())
    );

    let chat_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
        .fill(
            &AttemptDraft::from_shared(Arc::clone(&shared)),
            &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::OpenAiChat), "ep-oai"),
        )
        .unwrap();
    let chat_json = serde_json::to_value(&chat_out.payload).unwrap();
    assert_eq!(
        chat_json["messages"][0]["content"][0],
        json!({ "type": "text", "text": "plain text doc body" })
    );

    let resp_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
        .fill(
            &AttemptDraft::from_shared(Arc::clone(&shared)),
            &SlotContext::new(
                TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
                "ep-resp",
            ),
        )
        .unwrap();
    let resp_json = serde_json::to_value(&resp_out.payload).unwrap();
    assert_eq!(
        resp_json["input"][0]["content"][0],
        json!({ "type": "input_text", "text": "plain text doc body" })
    );

    let gem_out = GeminiApiDirectBuilder::new()
        .fill(
            &AttemptDraft::from_shared(Arc::clone(&shared)),
            &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem"),
        )
        .unwrap();
    let gem_json = serde_json::to_value(&gem_out.payload).unwrap();
    assert_eq!(
        gem_json["contents"][0]["parts"][0],
        json!({ "text": "plain text doc body" })
    );
}

#[test]
fn gemini_api_direct_forwards_audio_video_parts_and_rejects_local_file_uris() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::gemini::GeminiWireParser;

    let norm = GeminiWireParser::new(Some("gemini-3-flash".to_owned()), false)
        .parse_normalized(
            &serde_json::to_vec(&json!({"contents": [{"role": "user", "parts": [
                {"text": "watch"},
                {"inlineData": {"mimeType": "audio/x-wav", "data": "UklGRg=="}},
                {"fileData": {"mimeType": "video/mov", "fileUri": "https://e.test/v.mov"},
                 "videoMetadata": {"startOffset": "2s", "fps": 1},
                 "mediaResolution": "MEDIA_RESOLUTION_LOW"},
                {"fileData": {"mimeType": "video/mp4", "fileUri": "file:///etc/passwd"}}
            ]}]}))
            .unwrap(),
            &HeaderMap::new(),
        )
        .unwrap();
    let out = GeminiApiDirectBuilder::new()
        .fill(
            &AttemptDraft::from_shared(Arc::new(norm)),
            &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem"),
        )
        .unwrap();
    let parts = serde_json::to_value(&out.payload).unwrap()["contents"][0]["parts"].clone();
    assert_eq!(parts[1]["inlineData"]["mimeType"], "audio/wav");
    assert_eq!(parts[2]["fileData"]["mimeType"], "video/quicktime");
    assert_eq!(
        parts[2]["videoMetadata"],
        json!({"startOffset": "2s", "fps": 1})
    );
    assert_eq!(parts[2]["mediaResolution"], "MEDIA_RESOLUTION_LOW");
    assert!(!parts.to_string().contains("/etc/passwd"), "{parts}");
}

#[test]
fn anthropic_api_direct_replays_opaque_compaction_advisor_forwards_context_mgmt_and_betas() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "Check architecture"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "compaction",
                    "content": "Earlier summary"
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_direct_1",
                    "name": "advisor",
                    "input": {}
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "advisor_tool_result",
                    "tool_use_id": "srvtoolu_direct_1",
                    "content": {"type": "advisor_result", "text": "Confirmed."}
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem::user_text(2, "Continue"));
    let mut adv = FlatToolDef::function("advisor", None, json!({"type": "object"}));
    adv.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    adv.raw_server_spec = Some(json!({
        "type": "advisor_20260301",
        "name": "advisor",
        "model": "claude-opus-4-6",
        "input_schema": {"type": "object"}
    }));
    req.tools.push(adv);
    req.passthrough.anthropic_context_management = Some(json!({
        "edits": [{"type": "compact_20260112"}]
    }));
    req.params.response_format = Some(json!({"type": "json_schema", "schema": {"type": "object"}}));
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
    let out = AnthropicApiDirectBuilder::default()
        .fill(&draft, &ctx)
        .unwrap();
    let body = serde_json::to_value(&out.payload).unwrap();

    let asst_blocks = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(asst_blocks[0]["type"], "compaction");
    assert_eq!(asst_blocks[1]["type"], "server_tool_use");
    assert_eq!(asst_blocks[2]["type"], "advisor_tool_result");
    assert_eq!(
        body["context_management"]["edits"][0]["type"],
        "compact_20260112"
    );
    assert!(body["tools"][0].get("input_schema").is_none());
    let betas = out.headers.get("anthropic-beta").unwrap().to_str().unwrap();
    assert!(betas.contains("context-management-2025-06-27"));
    assert!(betas.contains("compact-2026-01-12"));
    assert!(betas.contains("advisor-tool-2026-03-01"));
    assert!(betas.contains("structured-outputs-2025-12-15"));
}

#[test]
fn openai_chat_decoder_preserves_same_chunk_and_no_done_relay_usage_without_masking_truncation() {
    let mut dec = OpenAiChatUpstreamEventDecoder::new();
    let mut events = Vec::new();
    dec.decode_chunk(
        None,
        &json!({"id": "c1", "model": "gpt-4.1", "choices": [{"index": 0, "delta": {"content": "Hi"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 50, "completion_tokens": 7}}).to_string(),
        &mut events,
    )
    .unwrap();
    dec.finish(&mut events).unwrap();

    let usage_pos = events
        .iter()
        .position(|e| matches!(e, FlatStreamEvent::Usage(_)))
        .expect("expected Usage event");
    let stop_pos = events
        .iter()
        .position(|e| matches!(e, FlatStreamEvent::Stop { .. }))
        .expect("expected Stop event");
    assert!(usage_pos < stop_pos);

    let mut trunc_dec = OpenAiChatUpstreamEventDecoder::new();
    let mut trunc_events = Vec::new();
    trunc_dec
        .decode_chunk(
            None,
            &json!({"id": "c2", "model": "gpt-4.1", "choices": [{"index": 0, "delta": {"content": "partial"}}]}).to_string(),
            &mut trunc_events,
        )
        .unwrap();
    trunc_dec.finish(&mut trunc_events).unwrap();
    assert!(
        !trunc_events
            .iter()
            .any(|e| matches!(e, FlatStreamEvent::Stop { .. })),
        "truncated Chat stream without finish_reason or [DONE] must not emit Stop"
    );
}

#[test]
fn anthropic_api_direct_preserves_valid_caller_betas_dedups_and_adds_1h_cache_beta() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    let mut sys = SystemDirective::custom_leading("System with 1h cache");
    sys.cache_control = Some(CacheControlMark::ephemeral(CacheTtl::OneHour));
    req.directives.push(sys);
    req.items.push(FlatItem::user_text(0, "Hello"));
    req.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!([
            "interleaved-thinking-2025-05-14",
            "interleaved-thinking-2025-05-14",
            "prompt-caching-2024-07-31",
            "bad\r\nheader",
            "sticky-drop-beta"
        ]),
    );
    req.after_parse();

    let mut ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-1");
    ctx.sticky_rejected_betas = vec!["STICKY-DROP-BETA".to_owned()];
    let out = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    let beta_hdr = out
        .headers
        .get("anthropic-beta")
        .expect("anthropic-beta header must be present")
        .to_str()
        .unwrap();
    let tokens: Vec<&str> = beta_hdr.split(',').collect();
    assert_eq!(
        tokens
            .iter()
            .filter(|&&t| t == "interleaved-thinking-2025-05-14")
            .count(),
        1,
        "duplicate caller beta must be deduplicated: {beta_hdr}"
    );
    assert!(tokens.contains(&"prompt-caching-2024-07-31"));
    assert!(tokens.contains(&"extended-cache-ttl-2025-04-11"));
    assert!(!tokens.contains(&"sticky-drop-beta"));
    assert!(!beta_hdr.contains('\r') && !beta_hdr.contains('\n'));

    let mut msg_1h_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    let mut user_item = FlatItem::user_text(0, "Cached user turn");
    user_item.cache_ttl = Some(CacheTtl::OneHour);
    msg_1h_req.items.push(user_item);
    msg_1h_req.after_parse();

    let out_1h = AnthropicApiDirectBuilder::default()
        .fill(
            &AttemptDraft::from_shared(Arc::new(msg_1h_req)),
            &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-1"),
        )
        .unwrap();
    let beta_1h = out_1h
        .headers
        .get("anthropic-beta")
        .expect("1h cache must auto-emit extended-cache-ttl-2025-04-11")
        .to_str()
        .unwrap();
    assert_eq!(beta_1h, "extended-cache-ttl-2025-04-11");

    let mut msg_5m_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    let mut user_5m = FlatItem::user_text(0, "5m cached user turn");
    user_5m.cache_ttl = Some(CacheTtl::FiveMin);
    msg_5m_req.items.push(user_5m);
    msg_5m_req.after_parse();

    let out_5m = AnthropicApiDirectBuilder::default()
        .fill(
            &AttemptDraft::from_shared(Arc::new(msg_5m_req)),
            &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-1"),
        )
        .unwrap();
    assert!(out_5m.headers.get("anthropic-beta").is_none());
}

#[test]
fn anthropic_api_direct_strips_top_p_temperature_top_k_when_thinking_active() {
    for proto in [
        WireProtocol::Anthropic,
        WireProtocol::Gemini,
        WireProtocol::OpenAiResponses,
    ] {
        let mut req =
            NormalizedFlatRequest::new(RoutingFacts::new(proto, "claude-sonnet-4-6", false));
        req.items.push(FlatItem::user_text(0, "Solve step by step"));
        req.params.thinking = ThinkingMode::Enabled {
            budget_tokens: Some(4096),
            display: None,
        };
        req.params.temperature = Some(0.4);
        req.params.top_p = Some(0.7);
        req.params.top_k = Some(40);
        req.after_parse();

        let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
        let out = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        let body = serde_json::to_value(&out.payload).unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(
            body.get("top_p").is_none(),
            "top_p must be stripped when thinking is active for {proto:?}: {body}"
        );
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_k").is_none());
    }

    let mut off_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    off_req.items.push(FlatItem::user_text(0, "Fast answer"));
    off_req.params.thinking = ThinkingMode::Disabled;
    off_req.params.temperature = Some(0.3);
    off_req.params.top_p = Some(0.7);
    off_req.params.top_k = Some(16);
    off_req.after_parse();

    let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
    let off_out = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(off_req)), &ctx)
        .unwrap();
    let off_body = serde_json::to_value(&off_out.payload).unwrap();
    assert_eq!(off_body["temperature"], json!(0.3));
    assert_eq!(off_body["top_p"], json!(0.7));
    assert_eq!(off_body["top_k"], json!(16));
}

#[test]
fn anthropic_api_direct_preserves_top_level_cache_control_beta_budget_and_ttl_cap() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.items.push(FlatItem::user_text(0, "Automatic cache"));
    req.passthrough.extra_fields.insert(
        "cache_control".to_owned(),
        json!({ "type": "ephemeral", "ttl": "1h", "scope": "global" }),
    );
    req.after_parse();

    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "ep-top-1",
    );
    let out_1h = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req.clone())), &ctx)
        .unwrap();
    assert_eq!(
        out_1h.payload.cache_control,
        Some(json!({ "type": "ephemeral", "ttl": "1h" })),
        "top-level cache_control must be forwarded with illegal scope stripped"
    );
    let beta_1h = out_1h
        .headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        beta_1h.contains("extended-cache-ttl-2025-04-11"),
        "top-level 1h cache_control must enable extended-cache-ttl beta, got: {beta_1h}"
    );

    let out_5m = AnthropicApiDirectBuilder::default()
        .with_cache_ttl(CacheTtl::FiveMin, true)
        .fill(&AttemptDraft::from_shared(Arc::new(req.clone())), &ctx)
        .unwrap();
    assert_eq!(
        out_5m.payload.cache_control,
        Some(json!({ "type": "ephemeral", "ttl": "5m" }))
    );
    let beta_5m = out_5m
        .headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        !beta_5m.contains("extended-cache-ttl-2025-04-11"),
        "5m-capped top-level cache_control must not attach extended-cache-ttl beta"
    );

    let mut rej_ctx = ctx.clone();
    rej_ctx
        .sticky_rejected_betas
        .push("extended-cache-ttl-2025-04-11".to_owned());
    let out_rej = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &rej_ctx)
        .unwrap();
    assert_eq!(
        out_rej.payload.cache_control,
        Some(json!({ "type": "ephemeral", "ttl": "5m" }))
    );

    let mut mono_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    let mut u = FlatItem::user_text(0, "Earlier 5m");
    u.cache_ttl = Some(CacheTtl::FiveMin);
    mono_req.items.push(u);
    mono_req.passthrough.extra_fields.insert(
        "cache_control".to_owned(),
        json!({ "type": "ephemeral", "ttl": "1h" }),
    );
    mono_req.after_parse();
    let out_mono = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(mono_req)), &ctx)
        .unwrap();
    assert_eq!(
        out_mono.payload.cache_control,
        Some(json!({ "type": "ephemeral", "ttl": "5m" }))
    );

    let mut cap_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    for i in 0..4 {
        let mut it = FlatItem::user_text(i, format!("msg {i}"));
        it.cache_ttl = Some(CacheTtl::FiveMin);
        cap_req.items.push(it);
    }
    cap_req.passthrough.extra_fields.insert(
        "cache_control".to_owned(),
        json!({ "type": "ephemeral", "ttl": "5m" }),
    );
    cap_req.after_parse();
    let out_cap = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(cap_req)), &ctx)
        .unwrap();
    assert!(
        out_cap.payload.cache_control.is_none(),
        "top-level cache_control must be dropped when 4 block breakpoints already fill the budget"
    );
}

#[test]
fn api_direct_gemini_and_anthropic_builders_strip_foreign_and_unknown_signatures_on_switch() {
    let mut gem_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        false,
    ));
    gem_req.items.push(FlatItem::user_text(0, "Hi"));
    gem_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("old direct thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                None,
                "sig_unknown_gem_direct_12345678",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    gem_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call_dir_1".to_owned(),
            name: "lookup".to_owned(),
            args_json: "{}".to_owned(),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some(CompactString::const_new("ep-gem-1")),
                "sig_foreign_gem_direct_12345678",
            )),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    gem_req.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("new ep-gem-2 thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some(CompactString::const_new("ep-gem-2")),
                "sig_own_gem_direct_87654321",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    gem_req.items.push(FlatItem::user_text(3, "Continue"));
    gem_req.after_parse();

    let mut gem_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem-2");
    gem_ctx.account_id = CompactString::const_new("ep-gem-2");
    gem_ctx.session_purified = true;
    gem_ctx.needs_signature_strip = true;

    let gem_out = GeminiApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(gem_req)), &gem_ctx)
        .unwrap();
    let gem_json = serde_json::to_string(&gem_out.payload).unwrap();
    assert!(
        !gem_json.contains("sig_unknown_gem_direct_12345678")
            && !gem_json.contains("sig_foreign_gem_direct_12345678")
            && !gem_json.contains("old direct thought"),
        "GeminiApiDirectBuilder must strip unknown/foreign signatures and thought blocks on purified sessions: {gem_json}"
    );
    assert!(
        gem_json.contains("sig_own_gem_direct_87654321"),
        "GeminiApiDirectBuilder must preserve verified same-endpoint thoughtSignature: {gem_json}"
    );

    let mut ant_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    ant_req.items.push(FlatItem::user_text(0, "Hi"));
    ant_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("old unknown".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                None,
                "sig_unknown_ant_direct_12345678",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    ant_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::AnthropicRedactedThinking {
                data: "redacted_unknown_direct_12345678".to_owned(),
                origin_account_id: None,
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    ant_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::text("reply"),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    ant_req.after_parse();

    let mut ant_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "ep-ant-2",
    );
    ant_ctx.account_id = CompactString::const_new("ep-ant-2");
    ant_ctx.session_purified = true;
    ant_ctx.needs_signature_strip = true;

    let ant_shared = Arc::new(ant_req);
    let ant_out = AnthropicApiDirectBuilder::default()
        .fill(
            &AttemptDraft::from_shared(Arc::clone(&ant_shared)),
            &ant_ctx,
        )
        .unwrap();
    let ant_json = serde_json::to_string(&ant_out.payload).unwrap();
    assert!(
        !ant_json.contains("sig_unknown_ant_direct_12345678")
            && !ant_json.contains("redacted_unknown_direct_12345678"),
        "AnthropicApiDirectBuilder must not emit unknown-owner thinking/redacted_thinking on purified sessions: {ant_json}"
    );

    let mut ant_owned_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    ant_owned_req.items.push(FlatItem::user_text(0, "Hi"));
    ant_owned_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("owned thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("ep-ant-2")),
                "sig_owned_ant_direct_switch_1234",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    ant_owned_req
        .items
        .push(FlatItem::assistant_text(1, "reply"));
    ant_owned_req.after_parse();
    let ant_owned_shared = Arc::new(ant_owned_req);

    let mut ant_sw_ctx = ant_ctx.clone();
    ant_sw_ctx.slot_switched = true;

    let sw_strip_draft = AttemptDraft::from_shared(Arc::clone(&ant_owned_shared));
    let sw_strip_json = serde_json::to_string(
        &AnthropicApiDirectBuilder::default()
            .fill(&sw_strip_draft, &ant_sw_ctx)
            .unwrap()
            .payload,
    )
    .unwrap();
    assert!(
        !sw_strip_json.contains("sig_owned_ant_direct_switch_1234"),
        "slot_switched with preserve_thinking_signatures=false must strip even same-account signature: {sw_strip_json}"
    );

    let mut sw_keep_draft = AttemptDraft::from_shared(ant_owned_shared);
    sw_keep_draft.preserve_thinking_signatures = true;
    let sw_keep_json = serde_json::to_string(
        &AnthropicApiDirectBuilder::default()
            .fill(&sw_keep_draft, &ant_sw_ctx)
            .unwrap()
            .payload,
    )
    .unwrap();
    assert!(
        sw_keep_json.contains("sig_owned_ant_direct_switch_1234"),
        "slot_switched with preserve_thinking_signatures=true must preserve signature: {sw_keep_json}"
    );

    let mut foreign_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    foreign_req.items.push(FlatItem::user_text(0, "Hi"));
    foreign_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("foreign thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-foreign")),
                "sig_foreign_account_reject_1234",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    foreign_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::AnthropicRedactedThinking {
                data: "redacted_foreign_account_reject_1234".to_owned(),
                origin_account_id: Some(CompactString::const_new("acct-foreign")),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    foreign_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("same thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("ep-ant-2")),
                "sig_same_account_keep_1234",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    foreign_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::AnthropicRedactedThinking {
                data: "redacted_unknown_keep_1234".to_owned(),
                origin_account_id: None,
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    foreign_req.items.push(FlatItem::assistant_text(1, "reply"));
    foreign_req.after_parse();
    let mut foreign_draft = AttemptDraft::from_shared(Arc::new(foreign_req));
    foreign_draft.preserve_thinking_signatures = true;
    let foreign_json = serde_json::to_string(
        &AnthropicApiDirectBuilder::default()
            .fill(&foreign_draft, &ant_sw_ctx)
            .unwrap()
            .payload,
    )
    .unwrap();
    assert!(
        !foreign_json.contains("sig_foreign_account_reject_1234")
            && !foreign_json.contains("redacted_foreign_account_reject_1234"),
        "foreign-owned thinking/redacted_thinking must be rejected even with preserve_thinking_signatures=true: {foreign_json}"
    );
    assert!(
        foreign_json.contains("sig_same_account_keep_1234")
            && foreign_json.contains("redacted_unknown_keep_1234"),
        "same-account and unknown-owner blocks must survive preserve_thinking_signatures=true: {foreign_json}"
    );
}

#[test]
fn gemini_api_direct_falls_back_to_semantic_auto_and_strips_raw_invalid_thinking_config() {
    let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem-1");

    let mut req3 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-3-pro",
        false,
    ));
    req3.items.push(FlatItem::user_text(0, "Hi"));
    req3.after_parse();
    let out3 = GeminiApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req3)), &ctx)
        .unwrap();
    assert_eq!(
        out3.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
        json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" })
    );

    let mut req25 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        false,
    ));
    req25.items.push(FlatItem::user_text(0, "Hi"));
    req25.after_parse();
    let out25 = GeminiApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req25)), &ctx)
        .unwrap();
    assert_eq!(
        out25.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
        json!({ "includeThoughts": true, "thinkingBudget": 8192 })
    );

    let mut req_bad = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-3-pro(turbo)",
        false,
    ));
    req_bad.items.push(FlatItem::user_text(0, "Hi"));
    req_bad.params.effort = Some(CompactString::const_new("bogus"));
    req_bad.params.thinking = ThinkingMode::Level {
        level: CompactString::const_new("bogus"),
    };
    req_bad.passthrough.gemini_generation_config = Some(json!({
        "thinkingConfig": { "thinkingLevel": "bogus" },
        "thinking_config": { "thinking_level": "bad" }
    }));
    req_bad.after_parse();
    let out_bad = GeminiApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req_bad)), &ctx)
        .unwrap();
    assert_eq!(
        out_bad.endpoint_path.as_str(),
        "/v1beta/models/gemini-3-pro:generateContent"
    );
    let gc = out_bad.payload.generation_config.as_ref().unwrap();
    assert!(gc.get("thinking_config").is_none());
    assert_eq!(
        gc["thinkingConfig"],
        json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" })
    );

    let mut req_off = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-3-pro",
        false,
    ));
    req_off.items.push(FlatItem::user_text(0, "Hi"));
    req_off.params.thinking = ThinkingMode::Disabled;
    req_off.after_parse();
    let out_off = GeminiApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req_off)), &ctx)
        .unwrap();
    assert_eq!(
        out_off.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
        json!({ "thinkingLevel": "LOW", "includeThoughts": false })
    );

    let mut req_non_think = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.0-flash",
        false,
    ));
    req_non_think.items.push(FlatItem::user_text(0, "Hi"));
    req_non_think.passthrough.gemini_generation_config = Some(json!({
        "thinkingConfig": { "thinkingLevel": "bogus" }
    }));
    req_non_think.after_parse();
    let out_non_think = GeminiApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req_non_think)), &ctx)
        .unwrap();
    assert!(out_non_think.payload.generation_config.is_none());
}

#[test]
fn gemini_api_direct_preserves_gemini4_xhigh_and_sanitizes_tool_schemas() {
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Gemini),
        "acct-gem-direct",
    );
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gemini-4-neon",
        false,
    ));
    req.params.thinking = ThinkingMode::Level {
        level: CompactString::const_new("xhigh"),
    };
    req.tools.push(FlatToolDef {
        custom_tool: false,
        namespace: None,
        namespace_raw_name: None,
        namespace_description: None,
        name: "search".to_owned(),
        description: Some("Search docs".to_owned()),
        input_schema: json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "query": { "type": "string" }
            },
            "required": ["query"],
            "additionalProperties": false
        }),
        server_tool_type: None,
        raw_server_spec: None,
        strict: Some(true),
        defer_loading: false,
        eager_input_streaming: None,
        cache_ttl: None,
        cache_scope: None,
    });
    req.items.push(FlatItem::user_text(0, "Hi"));
    req.after_parse();

    let out = GeminiApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    assert_eq!(
        out.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
        json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" })
    );
    let params = &out.payload.tools.as_ref().unwrap()[0]["functionDeclarations"][0]["parameters"];
    assert!(params.get("$schema").is_none());
    assert!(params.get("additionalProperties").is_none());

    for (raw_model, level, expected_level) in [
        ("gemini-4-Helium", "xhigh", "XHIGH"),
        ("gemini-Helium", "minimal", "MINIMAL"),
    ] {
        let mut h_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            raw_model,
            false,
        ));
        h_req.params.thinking = ThinkingMode::Level {
            level: CompactString::const_new(level),
        };
        h_req.items.push(FlatItem::user_text(0, "Hi"));
        h_req.after_parse();
        let h_out = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(h_req)), &ctx)
            .unwrap();
        assert_eq!(
            h_out.endpoint_path.as_str(),
            "/v1beta/models/gemini-helium:generateContent"
        );
        assert_eq!(
            h_out.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": expected_level })
        );
    }
}

#[test]
fn anthropic_api_direct_preserves_interleaved_thinking_tool_fields_and_open_loop_guard() {
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "acct-anth-direct",
    );

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.params.thinking = ThinkingMode::Adaptive {
        display: Some(CompactString::const_new("summarized")),
    };
    req.params.parallel_tool_calls = Some(false);
    req.params.response_format = Some(json!({
        "type": "json_schema",
        "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
    }));
    req.passthrough.extra_fields.insert(
        "output_config_task_budget".to_owned(),
        json!({ "total": 20000 }),
    );
    req.tools.push(FlatToolDef {
        custom_tool: false,
        namespace: None,
        namespace_raw_name: None,
        namespace_description: None,
        name: "lookup".to_owned(),
        description: Some("Lookup".to_owned()),
        input_schema: json!({ "type": "object", "properties": {} }),
        server_tool_type: None,
        raw_server_spec: Some(json!({
            "name": "lookup",
            "allowed_callers": ["direct"],
            "input_examples": [{}]
        })),
        strict: None,
        defer_loading: true,
        eager_input_streaming: None,
        cache_ttl: None,
        cache_scope: None,
    });
    req.items = vec![
        FlatItem::user_text(0, "go"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("first thought".to_owned()),
                signature: Some(VendorSignature {
                    proto: VendorProto::Anthropic,
                    raw_signature: "sig_1".to_owned(),
                    origin_account_id: Some(CompactString::const_new("acct-anth-direct")),
                }),
                sealed: None,
            },
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_1".to_owned(),
                name: "lookup".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("interleaved thought".to_owned()),
                signature: Some(VendorSignature {
                    proto: VendorProto::Anthropic,
                    raw_signature: "sig_2".to_owned(),
                    origin_account_id: Some(CompactString::const_new("acct-anth-direct")),
                }),
                sealed: None,
            },
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_1".to_owned(),
                tool_name: Some("lookup".to_owned()),
                output_text: "found".to_owned(),
                attachments: Vec::new(),
                loaded_tools: vec!["lookup".to_owned()],
                is_error: false,
            },
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
    ];
    req.after_parse();
    let out = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();

    assert_eq!(
        out.payload.thinking,
        Some(json!({ "type": "adaptive", "display": "summarized" }))
    );
    assert_eq!(
        out.payload.tool_choice,
        Some(json!({ "type": "auto", "disable_parallel_tool_use": true }))
    );
    let tool0 = &out.payload.tools.as_ref().unwrap()[0];
    assert_eq!(tool0["defer_loading"], true);
    assert_eq!(tool0["allowed_callers"], json!(["direct"]));
    assert_eq!(tool0["input_examples"], json!([{}]));
    let oc = out.payload.output_config.as_ref().unwrap();
    assert_eq!(oc["task_budget"], json!({ "total": 20000 }));
    assert_eq!(oc["format"]["schema"]["additionalProperties"], false);
    let asst_blocks = out.payload.messages[1]["content"].as_array().unwrap();
    assert_eq!(asst_blocks[0]["type"], "thinking");
    assert_eq!(asst_blocks[1]["type"], "tool_use");
    assert_eq!(asst_blocks[2]["type"], "thinking");
    let tr_content = out.payload.messages[2]["content"][0]["content"]
        .as_array()
        .unwrap();
    assert_eq!(tr_content[1]["type"], "tool_reference");
    assert_eq!(tr_content[1]["tool_name"], "lookup");

    let mut req_unsigned = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "claude-sonnet-4-6",
        false,
    ));
    req_unsigned.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(4096),
        display: None,
    };
    req_unsigned.items = vec![
        FlatItem::user_text(0, "go"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_1".to_owned(),
                name: "lookup".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "call_1".to_owned(),
                tool_name: Some("lookup".to_owned()),
                output_text: "done".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
            },
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
    ];
    req_unsigned.after_parse();
    let out_unsigned = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req_unsigned)), &ctx)
        .unwrap();
    assert!(
        out_unsigned.payload.thinking.is_none(),
        "open tool loop without signed thinking must disable thinking on ApiDirect"
    );
}

#[test]
fn anthropic_api_direct_serializes_inline_tool_ops_with_anthropic_wire_schema() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.items = vec![
        FlatItem::user_text(0, "start"),
        FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
                definition: json!({
                    "name": "lookup",
                    "description": "Lookup",
                    "input_schema": { "type": "object", "properties": {} }
                }),
            }),
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
                definition: json!({
                    "type": "tool_reference",
                    "tool_name": "search_docs"
                }),
            }),
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
                tool_name: "lookup".to_owned(),
            }),
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
        FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
                tool_name: "   ".to_owned(),
            }),
            cache_ttl: None,
            cache_scope: None,
            block_boundary: false,
            is_system_context: false,
            readonly_protected: false,
        },
    ];
    req.after_parse();
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "acct-anth-direct",
    );
    let out = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    let blocks = out.payload.messages[0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[1]["type"], "tool_addition");
    assert_eq!(blocks[1]["tool"]["type"], "tool_definition");
    assert_eq!(blocks[1]["tool"]["definition"]["name"], "lookup");
    assert_eq!(
        blocks[2],
        json!({
            "type": "tool_addition",
            "tool": {
                "type": "tool_reference",
                "name": "search_docs"
            }
        })
    );
    assert_eq!(
        blocks[3],
        json!({
            "type": "tool_removal",
            "tool": {
                "type": "tool_reference",
                "name": "lookup"
            }
        })
    );
}
#[test]
fn batch_d_outbound_governance_json_object_xhigh_tool_schema_and_forced_choice() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "claude-opus-5-5",
        false,
    ));
    req.items.push(FlatItem::user_text(0, "Run patch"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({"type": "compaction", "content": "summary"}),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem::user_text(2, "Continue"));
    req.params.temperature = Some(1.7);
    req.params.top_p = Some(1.3);
    req.params.effort = Some(CompactString::const_new("xhigh"));
    req.params.thinking = ThinkingMode::Adaptive {
        display: Some(CompactString::const_new("updates")),
    };
    req.params.response_format = Some(json!({ "type": "json_object" }));
    req.tool_choice = ToolChoice::Tool {
        name: "apply_patch".to_owned(),
    };
    let mut custom_tool = FlatToolDef::function(
        "apply_patch",
        Some("Apply a patch".to_owned()),
        json!({
            "allOf": [
                {
                    "type": "object",
                    "properties": { "input": { "type": "string" } },
                    "required": ["input"]
                }
            ]
        }),
    );
    custom_tool.custom_tool = true;
    custom_tool.raw_server_spec = Some(json!({
        "type": "custom",
        "name": "apply_patch",
        "format": { "syntax": "lark", "definition": "start: TEXT" }
    }));
    req.tools.push(custom_tool);
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
    let out = AnthropicApiDirectBuilder::default()
        .fill(&draft, &ctx)
        .unwrap();
    let body = serde_json::to_value(&out.payload).unwrap();
    assert!(
        body.get("thinking").is_none(),
        "forced tool_choice must disable thinking"
    );
    assert_eq!(
        body["tool_choice"],
        json!({"type": "tool", "name": "apply_patch"})
    );
    assert_eq!(
        body["temperature"],
        json!(1.0),
        "temperature clamped to 1.0"
    );
    assert_eq!(body["top_p"], json!(1.0), "top_p clamped to 1.0");
    assert_eq!(body["output_config"]["effort"], json!("xhigh"));
    assert_eq!(
        body["output_config"]["format"],
        json!({"type": "json_schema", "schema": {"type": "object"}})
    );
    assert!(
        body["output_config"]["format"]["schema"]
            .get("additionalProperties")
            .is_none(),
        "json_object must NEVER set additionalProperties: false"
    );
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    assert!(body["tools"][0]["input_schema"].get("allOf").is_none());
    assert!(
        body["tools"][0]["description"]
            .as_str()
            .unwrap()
            .contains("syntax=lark")
    );
    assert!(
        body["context_management"]["edits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "compact_20260112")
    );

    let mut bad_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-opus-5-5",
        false,
    ));
    bad_req.items.push(FlatItem::user_text(0, "hi"));
    bad_req.tools.push(FlatToolDef::function(
        "bad_tool",
        None,
        json!({"anyOf": [{"type": "string"}, {"type": "integer"}]}),
    ));
    bad_req.after_parse();
    assert!(
        AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(bad_req)), &ctx)
            .is_err()
    );

    let mut haiku_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-haiku-4-5-20251001",
        false,
    ));
    haiku_req.items.push(FlatItem::user_text(0, "hi"));
    haiku_req.params.thinking = ThinkingMode::Adaptive {
        display: Some(CompactString::const_new("updates")),
    };
    haiku_req.params.effort = Some(CompactString::const_new("low"));
    haiku_req.params.thinking_block_binding = Some(CompactString::const_new("strict"));
    haiku_req.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!(["thinking-binding-controls-2026-08-01"]),
    );
    haiku_req.after_parse();
    let haiku_out = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(haiku_req)), &ctx)
        .unwrap();
    let haiku_body = serde_json::to_value(&haiku_out.payload).unwrap();
    assert_eq!(haiku_body["thinking"]["type"], "enabled");
    assert_eq!(haiku_body["thinking"]["budget_tokens"], 2048);
    assert!(haiku_body["thinking"].get("display").is_none());
    assert_eq!(haiku_body["thinking"]["block_binding"], "strict");

    let mut oai_req =
        NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Anthropic, "gpt-5.4", false));
    oai_req.items.push(FlatItem::user_text(0, "hi"));
    oai_req.params.speed = Some(CompactString::const_new("fast"));
    oai_req.params.service_tier = Some(CompactString::const_new("fast"));
    oai_req.after_parse();
    let oai_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        "ep-oai",
    );
    let oai_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
        .fill(&AttemptDraft::from_shared(Arc::new(oai_req)), &oai_ctx)
        .unwrap();
    let oai_body = serde_json::to_value(&oai_out.payload).unwrap();
    assert!(
        oai_body.get("service_tier").is_none(),
        "ApiDirect must NEVER emit service_tier: fast"
    );
}

#[test]
fn direct_chat_json_recovers_part_arrays_and_legacy_calls() {
    for (msg, fr, expected_text, expected_calls, reason) in [
        (
            json!({"content":[{"type":"text","text":"one"},"two",{"type":"image","text":"hidden"}]}),
            "stop",
            "onetwo",
            0,
            FlatStopReason::EndTurn,
        ),
        (
            json!({"content":null,"function_call":{"name":"ping","arguments":"{\"x\":1}"}}),
            "stop",
            "",
            1,
            FlatStopReason::ToolUse,
        ),
        (
            json!({"tool_calls":[{"id":"call_ok","function":{"name":"ping","arguments":"{\"x\":1}"}}]}),
            "stop",
            "",
            1,
            FlatStopReason::ToolUse,
        ),
        (
            json!({"tool_calls":[],"function_call":{"name":"ping","arguments":"{\"x\":1}"}}),
            "function_call",
            "",
            1,
            FlatStopReason::ToolUse,
        ),
        (
            json!({"tool_calls":[{"function":{"name":"ping","arguments":"{\"x\":1}"}}]}),
            "length",
            "",
            1,
            FlatStopReason::MaxTokens,
        ),
        (
            json!({"content":"ok"}),
            "stop",
            "ok",
            0,
            FlatStopReason::EndTurn,
        ),
    ] {
        let response = OpenAiChatUpstreamEventDecoder::new()
            .decode_json(&json!({"choices":[{"message":msg,"finish_reason":fr}]}))
            .unwrap();
        let mut text = String::new();
        let mut calls = 0;
        for block in &response.blocks {
            match block {
                FlatBlock::Text { text: t, .. } => text.push_str(t),
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    ..
                } => {
                    assert!(!call_id.is_empty());
                    assert_eq!(name, "ping");
                    assert_eq!(args_json, "{\"x\":1}");
                    calls += 1;
                }
                _ => {}
            }
        }
        assert_eq!(text, expected_text);
        assert_eq!(calls, expected_calls);
        assert_eq!(response.stop_reason, reason);
    }
}

#[test]
fn chat_tool_stop_matches_collected_result_before_rendering() {
    let value = json!({"choices":[{"finish_reason":"stop","message":{"tool_calls":[{"id":"c","function":{"name":"ping","arguments":"{}"}}]}}]});
    let mut events = Vec::new();
    OpenAiChatUpstreamEventDecoder::new()
        .decode_json_events(&value, &mut events)
        .unwrap();
    let response = OpenAiChatUpstreamEventDecoder::new()
        .decode_json(&value)
        .unwrap();
    assert_eq!(response.stop_reason, FlatStopReason::ToolUse);
    assert!(
        matches!(
            events.last(),
            Some(FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                ..
            })
        ),
        "raw={:?} collected={:?}",
        events.last(),
        response.stop_reason
    );
}

#[test]
fn direct_chat_decode_render_distinguishes_idless_parallel_calls() {
    use gateway_proto::wire::{
        ClientResponseRenderer, openai_responses::OpenAiResponsesResponseRenderer,
    };

    let response = OpenAiChatUpstreamEventDecoder::new().decode_json(&json!({
        "id": "chatcmpl_real", "choices": [{"finish_reason":"tool_calls","message":{"tool_calls":[
            {"function":{"name":"read"}}, {"function":{"name":"read"}},
            {"id":"call_original","function":{"name":"read"}}
        ]}}]
    })).unwrap();
    let rendered = OpenAiResponsesResponseRenderer.render(&response).unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    let calls = &body["output"];
    assert_eq!(body["id"], "resp_chatcmpl_real");
    assert_ne!(calls[0]["call_id"], calls[1]["call_id"]);
    assert_eq!(calls[2]["call_id"], "call_original");
}

#[test]
fn any_upstream_decoder_decode_json_preserves_nonstreaming_parity() {
    let mut chat = crate::AnyUpstreamDecoder::OpenAiChat(OpenAiChatUpstreamEventDecoder::default());
    let mut evs = Vec::new();
    chat.decode_json_events(
        &json!({
            "id": "chatcmpl_ns", "model": "gemini-3-pro",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "reasoning_content": "think", "content": "hi",
                "extra_content": {"google": {"thought_signature": " sig_text "}},
                "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "a", "arguments": "{}"},
                     "extra_content": {"google": {"thoughtSignature": "sig_tool"}}},
                    {"id": "c2", "type": "function", "function": {"name": "b", "arguments": "{}"},
                     "extra_content": {"google": {"thought_signature": "bW9jmock"}}}
                ]}}]
        }),
        &mut evs,
    )
    .unwrap();
    assert!(
        evs.iter()
            .any(|e| matches!(e, FlatStreamEvent::ThinkingStart { index: 0, .. }))
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, FlatStreamEvent::TextDelta { index: 1, .. }))
    );
    assert!(evs.iter().any(|e| matches!(
        e,
        FlatStreamEvent::TextSignature { index: 1, signature } if signature.raw_signature == "sig_text"
    )));
    let tool_starts: Vec<(u32, bool)> = evs
        .iter()
        .filter_map(|e| match e {
            FlatStreamEvent::ToolCallStart {
                index, signature, ..
            } => Some((*index, signature.is_some())),
            _ => None,
        })
        .collect();
    assert_eq!(tool_starts, vec![(2, true), (3, false)]);
    let mut collector = FlatResultCollector::new();
    collector.extend_events(evs);
    let collected = collector.finish().unwrap();
    assert_eq!(collected.blocks.len(), 4, "no index collisions");

    let enc = "enc_adv_platform_decode_json_0001";
    let mut anth = crate::AnyUpstreamDecoder::Anthropic(
        crate::cc_native::ClaudeUpstreamEventDecoder::with_account_id("acct-pl"),
    );
    let mut evs = Vec::new();
    anth.decode_json_events(
        &json!({
            "id": "msg_pl", "model": "claude-opus-5-5", "stop_reason": "end_turn",
            "content": [
                {"type": "server_tool_use", "id": "srvtoolu_pl", "name": "advisor", "input": {}},
                {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_pl",
                 "content": {"type": "advisor_redacted_result", "encrypted_content": enc}},
                {"type": "text", "text": "ok"}
            ],
            "usage": {"input_tokens": 1, "output_tokens": 2, "service_tier": "priority",
                      "cache_creation": {"ephemeral_1h_input_tokens": 7}}
        }),
        &mut evs,
    )
    .unwrap();
    assert!(
        !evs.iter()
            .any(|e| matches!(e, FlatStreamEvent::ToolCallStart { .. }))
    );
    assert_eq!(
        evs.iter()
            .filter(|e| matches!(e, FlatStreamEvent::SealedThinking { .. }))
            .count(),
        2
    );
    assert!(evs.iter().any(|e| matches!(
        e,
        FlatStreamEvent::Usage(u) if u.cache_creation_1h_tokens == Some(7)
    )));
    assert_eq!(anth.upstream_service_tier().as_deref(), Some("priority"));
    assert!(
        gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            enc, "acct-pl", true
        )
    );
    assert!(
        !gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            enc,
            "acct-other",
            false
        )
    );

    let mut gap = crate::AnyUpstreamDecoder::GoogleInteractions(Box::new(
        crate::google_interactions::GoogleInteractionsUpstreamEventDecoder::new("gemini-3-pro"),
    ));
    let mut evs = Vec::new();
    gap.decode_json_events(
        &json!({"event_type": "interaction.completed",
                "interaction": {"id": "inter_ns", "status": "completed"}}),
        &mut evs,
    )
    .unwrap();
    assert!(evs.iter().any(|e| matches!(
        e,
        FlatStreamEvent::MessageStart { message_id, .. } if message_id == "inter_ns"
    )));
    assert!(
        evs.iter()
            .any(|e| matches!(e, FlatStreamEvent::Stop { .. }))
    );
    assert!(!evs.iter().any(|e| matches!(e, FlatStreamEvent::Error(_))));
}

#[test]
fn any_upstream_decoder_decode_json_works_for_all_four_protocols() {
    let mut anth =
        crate::AnyUpstreamDecoder::Anthropic(crate::cc_native::ClaudeUpstreamEventDecoder::new());
    let c1 = anth
        .decode_json(&json!({
            "id": "msg_1",
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "hello anth"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }))
        .unwrap();
    assert!(
        c1.blocks
            .iter()
            .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello anth"))
    );

    let mut chat = crate::AnyUpstreamDecoder::OpenAiChat(OpenAiChatUpstreamEventDecoder::default());
    let c2 = chat
        .decode_json(&json!({
            "id": "chatcmpl_1",
            "model": "gpt-5.4",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello chat"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 6}
        }))
        .unwrap();
    assert!(
        c2.blocks
            .iter()
            .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello chat"))
    );

    let mut resp = crate::AnyUpstreamDecoder::Responses(
        crate::codex_oauth::ResponsesUpstreamEventDecoder::default(),
    );
    let c3 = resp
        .decode_json(&json!({
            "id": "resp_1",
            "model": "gpt-5.4",
            "status": "completed",
            "output": [{"type": "message", "id": "m1", "role": "assistant", "content": [{"type": "output_text", "text": "hello resp"}]}],
            "usage": {"input_tokens": 8, "output_tokens": 4}
        }))
        .unwrap();
    assert!(
        c3.blocks
            .iter()
            .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello resp"))
    );

    let mut gem = crate::AnyUpstreamDecoder::Gemini(Box::new(
        crate::gemini_native::GeminiUpstreamEventDecoder::new(None, "gemini-3-pro"),
    ));
    let c4 = gem
        .decode_json(&json!({
            "responseId": "gem_1",
            "modelVersion": "gemini-3-pro",
            "candidates": [{"content": {"role": "model", "parts": [{"text": "hello gem"}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 3}
        }))
        .unwrap();
    assert!(
        c4.blocks
            .iter()
            .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello gem"))
    );
}

#[test]
fn openai_direct_responses_emits_normalized_tool_input_schema() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "gpt-5.4".to_owned();
    req.items.push(FlatItem::user_text(0, "hi"));
    req.tools.push(FlatToolDef::function(
        "lookup",
        Some("lookup item".to_owned()),
        json!({
            "allOf": [{
                "type": "object",
                "properties": { "key": { "type": "string" } },
                "required": ["key"]
            }]
        }),
    ));
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        "ep-1",
    );
    let outbound = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
        .fill(&draft, &ctx)
        .unwrap();
    let val = serde_json::to_value(&outbound.payload).unwrap();
    assert!(val["tools"][0]["parameters"].get("allOf").is_none());
    assert_eq!(val["tools"][0]["parameters"]["type"], "object");
    assert_eq!(
        val["tools"][0]["parameters"]["properties"]["key"]["type"],
        "string"
    );
}

#[test]
fn anthropic_direct_sanitizes_web_search_alias_and_drops_unsupported_openai_server_tools() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "claude-sonnet-4-6".to_owned();
    req.items.push(FlatItem::user_text(0, "find news"));

    let mut ws = FlatToolDef::function("web_search_preview", None, Value::Null);
    ws.server_tool_type = Some(CompactString::const_new("web_search_preview"));
    ws.raw_server_spec = Some(json!({
        "type": "web_search_preview",
        "search_context_size": "medium",
        "allowed_domains": ["example.com"]
    }));
    req.tools.push(ws);

    for foreign in ["image_generation", "code_interpreter", "file_search", "mcp"] {
        let mut ft = FlatToolDef::function(foreign, None, Value::Null);
        ft.server_tool_type = Some(CompactString::from(foreign));
        ft.raw_server_spec = Some(json!({ "type": foreign }));
        req.tools.push(ft);
    }

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
    let outbound = AnthropicApiDirectBuilder::new().fill(&draft, &ctx).unwrap();
    let tools = outbound.payload.tools.expect("web_search tool present");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["type"], "web_search_20250305");
    assert_eq!(tools[0]["name"], "web_search");
    assert_eq!(tools[0]["allowed_domains"], json!(["example.com"]));
    assert!(tools[0].get("search_context_size").is_none());
}

#[test]
fn openai_chat_and_gemini_direct_handle_text_x_enum_safely() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "gpt-5.4".to_owned();
    req.params.response_format = Some(json!({ "type": "enum", "values": ["OK", "RETRY"] }));
    req.items.push(FlatItem::user_text(0, "status?"));

    let draft = AttemptDraft::from_shared(Arc::new(req.clone()));
    let chat_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
        "ep-chat",
    );
    let chat_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
        .fill(&draft, &chat_ctx)
        .unwrap();
    let chat_val = serde_json::to_value(&chat_out.payload).unwrap();
    assert!(chat_val.get("response_format").is_none());
    let sys_msg = chat_val["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "system")
        .expect("enum directive system message");
    assert!(sys_msg["content"].as_str().unwrap().contains("OK\nRETRY"));

    req.facts.requested_model = "gemini-2.5-pro".to_owned();
    let gem_draft = AttemptDraft::from_shared(Arc::new(req));
    let gem_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem");
    let gem_out = GeminiApiDirectBuilder::new()
        .fill(&gem_draft, &gem_ctx)
        .unwrap();
    let gc = gem_out.payload.generation_config.expect("generationConfig");
    assert_eq!(gc["responseMimeType"], "text/x.enum");
    assert_eq!(
        gc["responseSchema"],
        json!({ "type": "STRING", "enum": ["OK", "RETRY"] })
    );
}

#[test]
fn gemini_direct_maps_responses_builtin_client_tools_and_filters_foreign_server_specs() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let body = json!({
        "model": "gemini-2.5-pro",
        "tools": [
            { "type": "shell" },
            { "type": "apply_patch" },
            { "type": "code_interpreter" },
            { "type": "file_search" }
        ],
        "input": [
            { "type": "message", "role": "user", "content": "patch and run" },
            { "type": "shell_call", "call_id": "sh_9", "action": { "commands": ["echo hi"] } },
            { "type": "shell_call_output", "call_id": "sh_9", "output": "hi" },
            { "type": "apply_patch_call", "call_id": "ap_9", "operation": { "type": "update_file", "path": "x.rs", "diff": "+1" } },
            { "type": "apply_patch_call_output", "call_id": "ap_9", "status": "completed", "output": "done" }
        ]
    });
    let req = OpenAiResponsesWireParser
        .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Gemini),
        "ep-gem-tools",
    );
    let out = GeminiApiDirectBuilder::new().fill(&draft, &ctx).unwrap();

    let tools = out.payload.tools.expect("tools");
    assert_eq!(tools.len(), 1);
    let decls = tools[0]["functionDeclarations"].as_array().unwrap();
    let names: Vec<&str> = decls.iter().filter_map(|d| d["name"].as_str()).collect();
    assert_eq!(names, vec!["shell", "apply_patch"]);

    let contents_str = serde_json::to_string(&out.payload.contents).unwrap();
    assert!(contents_str.contains("\"functionCall\""));
    assert!(contents_str.contains("\"functionResponse\""));
    assert!(contents_str.contains("\"shell\""));
    assert!(contents_str.contains("\"apply_patch\""));
}

#[test]
fn openai_chat_decode_json_extracts_cache_write_and_subtracts_disjoint_input() {
    let mut dec1 = OpenAiChatUpstreamEventDecoder::default();
    let mut evs1 = Vec::new();
    dec1.decode_json_events(
        &json!({
            "id": "chatcmpl_cw1",
            "model": "gpt-6.2-sol",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "ok" }
            }],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 50,
                "prompt_tokens_details": {
                    "cached_tokens": 200,
                    "cache_write_tokens": 300
                },
                "completion_tokens_details": {
                    "reasoning_tokens": 12
                }
            }
        }),
        &mut evs1,
    )
    .unwrap();
    let u1 = evs1
        .iter()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected Usage event for cache_write_tokens");
    assert_eq!(u1.input_tokens, Some(500));
    assert_eq!(u1.output_tokens, Some(50));
    assert_eq!(u1.cache_read_input_tokens, Some(200));
    assert_eq!(u1.cache_creation_input_tokens, Some(300));
    assert_eq!(u1.reasoning_tokens, Some(12));

    let mut dec2 = OpenAiChatUpstreamEventDecoder::default();
    let mut evs2 = Vec::new();
    dec2.decode_json_events(
        &json!({
            "id": "chatcmpl_cw2",
            "model": "gpt-6.2-sol",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "ok" }
            }],
            "usage": {
                "prompt_tokens": 800,
                "completion_tokens": 25,
                "prompt_tokens_details": {
                    "cache_creation_tokens": 250
                }
            }
        }),
        &mut evs2,
    )
    .unwrap();
    let u2 = evs2
        .iter()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected Usage event for cache_creation_tokens");
    assert_eq!(u2.input_tokens, Some(550));
    assert_eq!(u2.output_tokens, Some(25));
    assert_eq!(u2.cache_read_input_tokens, None);
    assert_eq!(u2.cache_creation_input_tokens, Some(250));

    let mut dec3 = OpenAiChatUpstreamEventDecoder::default();
    let mut evs3 = Vec::new();
    dec3.decode_json_events(
        &json!({
            "id": "chatcmpl_cw3",
            "model": "gpt-6.2-sol",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "ok" }
            }],
            "usage": {
                "prompt_tokens": 600,
                "completion_tokens": 10,
                "cached_tokens": 100,
                "cache_creation_tokens": 150
            }
        }),
        &mut evs3,
    )
    .unwrap();
    let u3 = evs3
        .iter()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .expect("expected Usage event for top-level cache_creation_tokens");
    assert_eq!(u3.input_tokens, Some(350));
    assert_eq!(u3.cache_read_input_tokens, Some(100));
    assert_eq!(u3.cache_creation_input_tokens, Some(150));
}

#[test]
fn anthropic_api_direct_normalizes_dotted_claude_alias_and_strips_incompatible_clear_thinking() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-1");
    let headers = HeaderMap::new();

    let raw = serde_json::to_vec(&json!({
        "model": "claude-opus-5.5",
        "max_tokens": 2048,
        "thinking": { "type": "between_tools" },
        "context_management": {
            "edits": [
                { "type": "clear_thinking_20251015", "keep": "all" },
                { "type": "compact_20260112" }
            ]
        },
        "messages": [{ "role": "user", "content": "hello" }]
    }))
    .unwrap();
    let parsed = AnthropicWireParser
        .parse_normalized(&raw, &headers)
        .unwrap();
    let out = AnthropicApiDirectBuilder::new()
        .fill(&AttemptDraft::from_shared(Arc::new(parsed)), &ctx)
        .unwrap();
    assert_eq!(out.payload.model, "claude-opus-5-5");
    assert_eq!(
        out.payload.context_management,
        Some(json!({ "edits": [{ "type": "compact_20260112" }] }))
    );

    for model in ["claude-sonnet-5.6", "claude-opus-5-6"] {
        let raw = serde_json::to_vec(&json!({
            "model": model,
            "thinking": { "type": "between_tools" },
            "messages": [{ "role": "user", "content": "hello" }]
        }))
        .unwrap();
        let parsed = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        let out = AnthropicApiDirectBuilder::new()
            .fill(&AttemptDraft::from_shared(Arc::new(parsed)), &ctx)
            .unwrap();
        assert_eq!(out.payload.thinking, Some(json!({"type": "adaptive"})));
    }

    let raw_dis = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5.5",
        "max_tokens": 2048,
        "thinking": { "type": "disabled" },
        "context_management": {
            "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }]
        },
        "messages": [{ "role": "user", "content": "hello" }]
    }))
    .unwrap();
    let parsed_dis = AnthropicWireParser
        .parse_normalized(&raw_dis, &headers)
        .unwrap();
    let out_dis = AnthropicApiDirectBuilder::new()
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_dis)), &ctx)
        .unwrap();
    assert_eq!(out_dis.payload.model, "claude-sonnet-5-5");
    assert_eq!(out_dis.payload.context_management, None);
}

#[test]
fn anthropic_api_direct_emits_omitted_empty_and_none_thinking_across_signature_formats() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-opus-4-7",
        false,
    ));
    req.params.thinking = ThinkingMode::Adaptive { display: None };
    req.items.push(FlatItem::user_text(0, "resume multi-model"));
    for (text, sig) in [
        (Some("v0 summary".to_owned()), Some("EvUBGgyfeWS8IC1G_V0")),
        (Some(String::new()), Some("EoYICosBCBAYAipA_V16_EMPTY")),
        (None, Some("ErgECokBCA8YAipA_V15_NONE")),
        (None, Some("CAISrQQKhwEIEBgC_V2_NONE")),
        (Some("unsigned drop".to_owned()), None),
        (Some("empty sig drop".to_owned()), Some("")),
    ] {
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text,
                signature: sig.map(|s| VendorSignature::new(VendorProto::Anthropic, None, s)),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
    }
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::AnthropicRedactedThinking {
                data: String::new(),
                origin_account_id: None,
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem::assistant_text(1, "answer"));
    req.items.push(FlatItem::user_text(2, "continue"));
    req.after_parse();

    let expected = vec![
        ("v0 summary", "EvUBGgyfeWS8IC1G_V0"),
        ("", "EoYICosBCBAYAipA_V16_EMPTY"),
        ("", "ErgECokBCA8YAipA_V15_NONE"),
        ("", "CAISrQQKhwEIEBgC_V2_NONE"),
    ];

    let shared_req = Arc::new(req);
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "ep-ant-omitted",
    );
    let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_req));
    draft.preserve_thinking_signatures = true;
    let built = AnthropicApiDirectBuilder::default()
        .fill(&draft, &ctx)
        .unwrap();
    let wire_blocks = built.payload.messages[1]["content"].as_array().unwrap();
    let thinking_blocks: Vec<(&str, &str)> = wire_blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("thinking"))
        .map(|b| {
            (
                b.get("thinking").and_then(Value::as_str).unwrap(),
                b.get("signature").and_then(Value::as_str).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        thinking_blocks, expected,
        "AnthropicApiDirectBuilder must emit omitted empty and None thinking blocks while dropping unsigned/empty-sig blocks"
    );
    assert!(
        !wire_blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("redacted_thinking")),
        "AnthropicApiDirectBuilder must drop empty redacted_thinking blocks"
    );

    let ctx_cc = SlotContext::new(TargetChannel::CcNativeCrag, "slot-cc-omitted");
    let mut draft_cc = AttemptDraft::from_shared(shared_req);
    draft_cc.preserve_thinking_signatures = true;
    let built_cc = crate::cc_native::CcNativeBuilder::new()
        .fill_with_options(
            &draft_cc,
            &ctx_cc,
            &crate::cc_native::CcNativeBuildOptions::default(),
        )
        .unwrap();
    let cc_asst_blocks = built_cc
        .payload
        .messages
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .unwrap();
    let cc_thinking_blocks: Vec<(&str, &str)> = cc_asst_blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("thinking"))
        .map(|b| {
            (
                b.get("thinking").and_then(Value::as_str).unwrap(),
                b.get("signature").and_then(Value::as_str).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        cc_thinking_blocks, expected,
        "CcNativeBuilder must match AnthropicApiDirectBuilder parity and drop empty-signature thinking blocks"
    );
    assert!(
        !cc_asst_blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("redacted_thinking")),
        "CcNativeBuilder must drop empty redacted_thinking blocks"
    );
}

#[test]
fn anthropic_direct_scrubs_dirty_tools_unions_advisor_and_repairs_orphan_tool_pairs() {
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "ep-dirty",
    );

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        false,
    ));
    req.items.push(FlatItem::user_text(0, "go"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": "bad/srv-id",
                    "name": "web_search",
                    "input": {}
                }),
            }),
        },
        cache_ttl: None,
        cache_scope: None,
        block_boundary: true,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_direct_orphan".to_owned(),
            name: "lookup".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        cache_ttl: None,
        cache_scope: None,
        block_boundary: true,
        is_system_context: false,
        readonly_protected: false,
    });
    let mut bash = FlatToolDef::function("bash", None, Value::Null);
    bash.server_tool_type = Some(CompactString::const_new("bash_20250124"));
    bash.raw_server_spec = Some(json!({
        "type": "bash_20250124",
        "name": "bash",
        "model": "group/ds-km"
    }));
    req.tools.push(bash);
    req.tools.push(FlatToolDef::function(
        "lookup",
        Some("Lookup item".to_owned()),
        json!({
            "type": "object",
            "anyOf": [
                { "properties": { "id": { "type": "string" } }, "required": ["id"] },
                { "properties": { "slug": { "type": "string" } }, "required": ["slug"] }
            ]
        }),
    ));
    req.after_parse();

    let out = AnthropicApiDirectBuilder::default()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    let tools = out.payload.tools.as_ref().unwrap();
    assert!(tools[0].get("model").is_none());
    assert!(tools[1]["input_schema"].get("anyOf").is_none());
    assert!(tools[1]["input_schema"]["properties"].get("id").is_some());
    assert!(tools[1]["input_schema"]["properties"].get("slug").is_some());
    let srv_id = out.payload.messages[1]["content"][0]["id"]
        .as_str()
        .unwrap();
    assert!(gateway_proto::is_valid_anthropic_server_tool_use_id(srv_id));
    let last = out.payload.messages.last().unwrap();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"][0]["type"], "tool_result");
    assert_eq!(last["content"][0]["tool_use_id"], "toolu_direct_orphan");

    let mut bad_adv = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        false,
    ));
    bad_adv.items.push(FlatItem::user_text(0, "hi"));
    let mut adv = FlatToolDef::function("advisor", None, Value::Null);
    adv.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    adv.raw_server_spec = Some(json!({
        "type": "advisor_20260301",
        "name": "advisor",
        "model": "group/ds-km"
    }));
    bad_adv.tools.push(adv);
    bad_adv.after_parse();
    assert!(
        AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(bad_adv)), &ctx)
            .is_err()
    );
}

#[test]
fn openai_direct_sends_no_ciphertext_of_another_account() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesWireParser, codex_ciphertext_claim, record_codex_encrypted_content_owner,
    };
    let fill = |mode, endpoint: &str, purified: bool, item: Value| {
        let body = json!({"model": "gpt-5.4", "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
            item, {"type": "function_call_output", "call_id": "call_1", "output": "ok"}]});
        let request = OpenAiResponsesWireParser
            .parse_normalized(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
            .unwrap();
        let mut ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            endpoint,
        );
        ctx.account_id = endpoint.into();
        ctx.session_purified = purified;
        OpenAiApiDirectBuilder::new(mode)
            .fill(&AttemptDraft::from_shared(Arc::new(request)), &ctx)
            .map(|out| serde_json::to_string(&out.payload).unwrap())
    };
    let call = |text: &str, label: Value| {
        json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "lookup",
            "arguments": json!({"q": text}).to_string(), "encrypted_function_args": label})
    };
    for mode in [
        OpenAiDirectWireMode::ChatCompletions,
        OpenAiDirectWireMode::Responses,
    ] {
        let responses = mode == OpenAiDirectWireMode::Responses;
        let blob = |kind: &str| format!("gAAAAA-direct-{responses}-{kind}");
        for (kind, label) in [("labelled", json!(["q"])), ("bare", Value::Null)] {
            let known = blob(kind);
            record_codex_encrypted_content_owner(&known, "ep-own");
            for purified in [false, true] {
                let sent = fill(mode, "ep-own", purified, call(&known, label.clone()));
                assert!(sent.unwrap().contains(&known), "{known}");
                let refusal = fill(mode, "ep-other", purified, call(&known, label.clone()));
                let refusal = refusal.unwrap_err().to_string();
                assert!(refusal.contains("start a new conversation"), "{refusal}");
                assert!(!refusal.contains("gAAAAA"), "{refusal}");
            }
        }
        let unknown = blob("unknown");
        assert!(fill(mode, "ep-own", true, call(&unknown, json!(["q"]))).is_err());
        assert!(fill(mode, "ep-own", false, call(&unknown, json!(["q"]))).is_ok());
        assert!(fill(mode, "ep-other", false, call(&unknown, json!(["q"]))).is_err());
        assert!(fill(mode, "ep-own", true, call(&unknown, json!(["q"]))).is_ok());
        for purified in [false, true] {
            let sent = fill(mode, "ep-other", purified, call("gAAAAA-plain", json!([])));
            assert!(sent.unwrap().contains("gAAAAA-plain"));
        }
        let summary = blob("summary");
        let compaction = json!({"type": "compaction", "encrypted_content": summary});
        let sent = fill(mode, "ep-own", false, compaction.clone()).unwrap();
        assert_eq!(sent.contains(&summary), responses);
        assert_eq!(codex_ciphertext_claim(&summary).is_some(), responses);
        let sent = fill(mode, "ep-other", false, compaction).unwrap();
        assert!(!responses || !sent.contains(&summary), "{sent}");
    }
}

#[test]
fn openai_api_direct_respects_pool_service_tier_policy_for_chat_and_responses() {
    use gateway_ir::PoolServiceTierPolicy;

    let make_draft = |model: &str, client_tier: Option<&str>| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            model,
            true,
        ));
        req.items.push(FlatItem::user_text(0, "ping"));
        if let Some(tier) = client_tier {
            req.params.service_tier = Some(CompactString::new(tier));
        }
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    for mode in [
        OpenAiDirectWireMode::ChatCompletions,
        OpenAiDirectWireMode::Responses,
    ] {
        let target = if mode == OpenAiDirectWireMode::ChatCompletions {
            TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
        } else {
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
        };

        let mut fast_ctx = SlotContext::new(target, "ep-oai-1");
        fast_ctx.service_tier_policy = PoolServiceTierPolicy::ForceFast;
        let fast_out = OpenAiApiDirectBuilder::new(mode)
            .fill(&make_draft("gpt-5.4", Some("flex")), &fast_ctx)
            .unwrap();
        let fast_body = serde_json::to_value(&fast_out.payload).unwrap();
        assert_eq!(fast_body["model"], "gpt-5.4");
        assert_eq!(fast_body["service_tier"], "priority");

        let mut unsup_ctx = SlotContext::new(target, "ep-oai-1");
        unsup_ctx.service_tier_policy = PoolServiceTierPolicy::ForceFast;
        unsup_ctx.service_tier_priority_supported = Some(false);
        let unsup_out = OpenAiApiDirectBuilder::new(mode)
            .fill(&make_draft("gpt-5.4", Some("priority")), &unsup_ctx)
            .unwrap();
        let unsup_body = serde_json::to_value(&unsup_out.payload).unwrap();
        assert!(unsup_body.get("service_tier").is_none());

        let mut std_ctx = SlotContext::new(target, "ep-oai-1");
        std_ctx.service_tier_policy = PoolServiceTierPolicy::ForceStandard;
        let std_out = OpenAiApiDirectBuilder::new(mode)
            .fill(&make_draft("gpt-5.4-fast", Some("priority")), &std_ctx)
            .unwrap();
        let std_body = serde_json::to_value(&std_out.payload).unwrap();
        assert_eq!(std_body["model"], "gpt-5.4");
        assert!(std_body.get("service_tier").is_none());

        let mut mapped_fast = BTreeMap::new();
        mapped_fast.insert("gpt-5.4".to_owned(), "gpt-5.4-fast".to_owned());
        let std_mapped_out = OpenAiApiDirectBuilder::new(mode)
            .with_model_map(mapped_fast.clone())
            .fill(&make_draft("gpt-5.4", Some("priority")), &std_ctx)
            .unwrap();
        let std_mapped_body = serde_json::to_value(&std_mapped_out.payload).unwrap();
        assert_eq!(std_mapped_body["model"], "gpt-5.4");
        assert!(std_mapped_body.get("service_tier").is_none());

        let mut std_override_ctx = std_ctx.clone();
        std_override_ctx.model_override = Some("gpt-5.4-fast".to_owned());
        let std_ov_out = OpenAiApiDirectBuilder::new(mode)
            .fill(&make_draft("gpt-5.4", None), &std_override_ctx)
            .unwrap();
        let std_ov_body = serde_json::to_value(&std_ov_out.payload).unwrap();
        assert_eq!(std_ov_body["model"], "gpt-5.4");
        assert!(std_ov_body.get("service_tier").is_none());

        let unsup_mapped_out = OpenAiApiDirectBuilder::new(mode)
            .with_model_map(mapped_fast)
            .fill(&make_draft("gpt-5.4", None), &unsup_ctx)
            .unwrap();
        let unsup_mapped_body = serde_json::to_value(&unsup_mapped_out.payload).unwrap();
        assert_eq!(unsup_mapped_body["model"], "gpt-5.4");
        assert!(unsup_mapped_body.get("service_tier").is_none());

        let follow_ctx = SlotContext::new(target, "ep-oai-1");
        let follow_out = OpenAiApiDirectBuilder::new(mode)
            .fill(&make_draft("gpt-5.4", Some("flex")), &follow_ctx)
            .unwrap();
        let follow_body = serde_json::to_value(&follow_out.payload).unwrap();
        assert_eq!(follow_body["service_tier"], "flex");
    }
}
