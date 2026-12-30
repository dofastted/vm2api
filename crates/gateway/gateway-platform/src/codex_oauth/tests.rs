use super::*;
use crate::{DecodeError, UpstreamEventDecoder};
use gateway_ir::{
    FlatItem, FlatResultCollector, FlatStopReason, FlatStreamEvent, NormalizedFlatRequest,
    ReminderWrapper, RoutingFacts, TargetChannel, WireProtocol,
};

#[test]
fn responses_decode_render_keeps_reasoning_id_and_scopes_missing_ids_to_one_turn() {
    use gateway_proto::wire::{
        ClientResponseRenderer, openai_responses::OpenAiResponsesResponseRenderer,
    };

    let render = || {
        let response = ResponsesUpstreamEventDecoder::new().decode_json(&json!({
            "status": "completed", "output": [
                {"type":"reasoning", "id":"rs_original", "summary":[{"type":"summary_text","text":"plan"}]},
                {"type":"function_call", "name":"read", "arguments":"{}"},
                {"type":"function_call", "name":"read", "arguments":"{}"}
            ]
        })).unwrap();
        let rendered = OpenAiResponsesResponseRenderer.render(&response).unwrap();
        serde_json::from_slice::<Value>(&rendered.body).unwrap()
    };
    let first = render();
    let second = render();
    assert_ne!(first["id"], second["id"]);
    assert_ne!(
        first["output"][1]["call_id"],
        second["output"][1]["call_id"]
    );
    assert_ne!(first["output"][1]["call_id"], first["output"][2]["call_id"]);
    assert_eq!(first["output"][0]["id"], "rs_original");
    assert!(first["output"][0].get("encrypted_content").is_none());
}

#[test]
fn responses_video_references_stay_in_user_content() {
    use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};
    let parser = OpenAiResponsesWireParser;
    for (execution, id_field, id) in [
        ("client", "video_id", "clip"),
        ("server", "file_id", "file-clip"),
    ] {
        let reference = json!({"type":"input_video_reference","execution":execution,
            (id_field):id,"prompt_cache_breakpoint":{"mode":"explicit"}});
        let content = json!([{"type":"input_text","text":"before"}, reference,
            {"type":"input_text","text":"after"}]);
        let tools = json!([{"type":"video_read","execution":execution}]);
        let raw = serde_json::to_vec(&json!({"model":"gpt-6.3-astra","tools":tools,
            "input":[{"role":"user","content":content}]}))
        .unwrap();
        let headers = HeaderMap::new();
        let mut req = parser.parse(&raw, &headers).unwrap();
        req.after_parse();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "video-slot");
        let payload = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap().payload;
        assert_eq!(payload.input.len(), 1);
        assert_eq!(payload.input[0]["content"], content);
        assert_eq!(serde_json::to_value(payload.tools).unwrap(), tools);
        assert!(parser.extract_facts(&raw, &headers).unwrap().has_media);
        let mut switched = ctx;
        switched.slot_switched = true;
        let retry = CodexOAuthBuilder::new()
            .fill(&draft, &switched)
            .unwrap()
            .payload;
        assert!(
            !serde_json::to_string(&retry.input)
                .unwrap()
                .contains("input_video_reference")
        );
    }
}

#[test]
fn responses_video_reference_preserves_following_directive() {
    use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};
    let reference = json!({"type":"input_video_reference","execution":"client","video_id":"clip"});
    let raw = serde_json::to_vec(&json!({"model":"gpt-6.3-astra","input":[
        {"role":"user","content":"start"},
        {"role":"assistant","content":"ready"},
        {"role":"user","content":[reference]},
        {"role":"developer","content":"only report the colors"},
        {"role":"user","content":"go"}
    ]}))
    .unwrap();
    let mut req = OpenAiResponsesWireParser
        .parse(&raw, &HeaderMap::new())
        .unwrap();
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "video-slot");
    let payload = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap().payload;
    assert_eq!(payload.input[2]["content"][0], reference);
    assert_eq!(payload.input[3]["role"], "developer");
    assert_eq!(
        payload.input[3]["content"][0]["text"],
        "only report the colors"
    );
    assert_eq!(payload.input[4]["content"][0]["text"], "go");
}

#[test]
fn responses_video_tool_outputs_replay_as_user_items() {
    use crate::api_direct::{OpenAiApiDirectBuilder, OpenAiDirectWireMode};
    use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};
    for name in ["video_metadata_call", "video_read_call"] {
        let call = json!({"type":name,"call_id":"vc_1","video_id":"clip"});
        let result = json!({"type":format!("{name}_output"),"call_id":"vc_1","output":[]});
        let reference =
            json!({"type":"input_video_reference","execution":"client","video_id":"clip"});
        let raw = json!({"model":"gpt-6.3-astra","input":[
            {"role":"user","content":[{"type":"input_text","text":"inspect"},reference]},
            call,result
        ]});
        let mut req = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&raw).unwrap(), &HeaderMap::new())
            .unwrap();
        req.after_parse();
        assert_eq!(req.items[req.items.len() - 2].role, FlatRole::Assistant);
        assert_eq!(req.items.last().unwrap().role, FlatRole::User);
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let native = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
            raw_inbound_body: Some(raw),
            ..Default::default()
        });
        let direct = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses);
        for (switched, purified) in [(false, false), (true, false), (false, true)] {
            let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "video-slot");
            ctx.slot_switched = switched;
            ctx.session_purified = purified;
            let mut api_ctx = ctx.clone();
            api_ctx.channel = TargetChannel::ApiDirect(WireProtocol::OpenAiResponses);
            for body in [
                json!(CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap().payload),
                json!(native.fill(&draft, &ctx).unwrap().payload),
                json!(direct.fill(&draft, &api_ctx).unwrap().payload),
            ] {
                let input = &body["input"];
                assert_eq!(input[0]["content"][0]["text"], "inspect");
                if switched || purified {
                    assert_eq!(input.as_array().unwrap().len(), 1);
                    assert_eq!(input[0]["content"].as_array().unwrap().len(), 1);
                } else {
                    assert_eq!(input[0]["content"][1], reference);
                    assert_eq!(input[1], call);
                    assert_eq!(input[2], result);
                }
            }
        }
    }
}

#[test]
fn responses_compaction_survives_stream_and_terminal_replay() {
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
    };
    use gateway_proto::wire::{ClientResponseRenderer, ClientStreamEncoder};

    let item = json!({"type":"compaction","id":"cmp_test","encrypted_content":"sealed-test"});
    let response = json!({"id":"resp_c","status":"completed","output":[item]});
    for mode in ["json", "done_and_terminal", "done_only", "terminal_only"] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        if mode == "json" {
            decoder.decode_json_events(&response, &mut events).unwrap();
        } else {
            let mut frames = vec![json!({"type":"response.output_item.added",
                "output_index":0,"item":{"type":"compaction"}})];
            if mode != "terminal_only" {
                frames.push(json!({"type":"response.output_item.done","item":item}));
            }
            let mut terminal = response.clone();
            if mode == "done_only" {
                terminal["output"] = json!([]);
            }
            frames.push(json!({"type":"response.completed","response":terminal}));
            for frame in frames {
                decoder
                    .decode_chunk(None, &frame.to_string(), &mut events)
                    .unwrap();
            }
            decoder.finish(&mut events).unwrap();
        }
        let mut collector = FlatResultCollector::new();
        let mut sse = OpenAiResponsesStreamEncoder::new_sse();
        let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
        let mut sse_bytes = bytes::BytesMut::new();
        let mut ws_frames = Vec::<Value>::new();
        for event in events {
            collector.push(event.clone());
            sse.encode(event.clone(), &mut sse_bytes).unwrap();
            for frame in ws.encode_ws_frames(event).unwrap() {
                ws_frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        let rendered = OpenAiResponsesResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let aggregate: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(aggregate["output"], response["output"], "{mode}");
        let sse_frames: Vec<Value> = std::str::from_utf8(&sse_bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        for frames in [&sse_frames, &ws_frames] {
            let emitted: Vec<_> = frames
                .iter()
                .filter(|frame| frame["type"] == "response.output_item.done")
                .collect();
            assert_eq!(emitted.len(), 1, "{mode}");
            assert_eq!(emitted[0]["item"], item, "{mode}");
            let terminal = frames.last().unwrap();
            assert_eq!(terminal["type"], "response.completed", "{mode}");
            assert_eq!(terminal["response"]["output"], response["output"], "{mode}");
        }
    }
}

#[test]
fn responses_compaction_does_not_invent_a_checkpoint() {
    let mut events = Vec::new();
    ResponsesUpstreamEventDecoder::new().decode_json_events(&json!({
        "id":"resp_c", "status":"completed","output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"not a checkpoint"}]},
            {"type":"compaction_trigger"},
            {"type":"compaction"},
            {"type":"compaction","encrypted_content":" "},
            {"type":"compaction","encrypted_content":42}
        ]
    }),&mut events).unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, FlatStreamEvent::SealedThinking { .. }))
    );
}

#[test]
fn responses_video_callbacks_survive_json_sse_and_websocket_once_in_order() {
    use gateway_proto::wire::anthropic::{AnthropicResponseRenderer, AnthropicStreamEncoder};
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
    };
    use gateway_proto::wire::{ClientResponseRenderer, ClientStreamEncoder};

    let metadata = json!({"type":"video_metadata_call","id":"vm_1","call_id":"call_meta",
        "execution":"client","video_id":"clip"});
    let read = json!({"type":"video_read_call","id":"vr_1","call_id":"call_read",
        "execution":"client","video_id":"clip","status":"completed","start_seconds":0.25,
        "end_seconds":2.5,"frames":{"fps":2},"modalities":["frames","audio"]});
    let message = json!({"type":"message","role":"assistant","id":"msg_1",
        "content":[{"type":"output_text","text":"inspecting"}]});
    let meta_result = json!({"type":"video_metadata_call_output","call_id":"call_meta",
        "output":{"duration_seconds":3.5}});
    let read_result = json!({"type":"video_read_call_output","call_id":"call_read",
        "output":[{"type":"input_text","text":"frame"}]});
    let server_read = json!({"type":"video_read_call","id":"vr_2","execution":"server",
        "file_id":"file-sample","start_seconds":0,"end_seconds":1});
    let unknown = json!({"type":"video_unknown_call","call_id":"ignored"});
    let response = json!({"id":"resp_1","status":"completed",
        "output":[metadata,read,message,meta_result,read_result,server_read,unknown]});
    for mode in ["json", "stream", "compact", "terminal_only"] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        if mode == "json" {
            decoder.decode_json_events(&response, &mut events).unwrap();
        } else {
            let mut frames = vec![json!({"type":"response.created","response":{"id":"resp_1"}})];
            if mode != "terminal_only" {
                let read_done = if mode == "compact" {
                    read.clone()
                } else {
                    // The terminal envelope supplies the missing call_id and read options.
                    json!({"type":"video_read_call","status":"completed"})
                };
                frames.extend([
                    json!({"type":"response.output_item.added","output_index":0,"item":metadata}),
                    json!({"type":"response.output_item.added","output_index":1,
                        "item":{"type":"video_read_call","id":"vr_1","status":"in_progress"}}),
                    // A later message can arrive before either video callback completes.
                    json!({"type":"response.output_item.done","output_index":2,"item":message}),
                    json!({"type":"response.output_item.done","item_id":"vr_1","item":read_done}),
                    json!({"type":"response.output_item.done","output_index":0,
                        "item":{"type":"video_metadata_call"}}),
                    json!({"type":"response.output_item.done","item":metadata}),
                    json!({"type":"response.output_item.done","output_index":3,"item":meta_result}),
                    json!({"type":"response.output_item.done","output_index":4,"item":read_result}),
                    json!({"type":"response.output_item.done","output_index":5,"item":server_read}),
                    json!({"type":"response.output_item.done","output_index":6,"item":unknown}),
                ]);
            }
            let mut terminal = response.clone();
            if mode == "compact" {
                terminal["output"] = json!([]);
            }
            frames.push(json!({"type":"response.completed","response":terminal}));
            for frame in frames {
                decoder
                    .decode_chunk(None, &frame.to_string(), &mut events)
                    .unwrap();
            }
            decoder.finish(&mut events).unwrap();
        }

        let mut collector = FlatResultCollector::new();
        let mut sse = OpenAiResponsesStreamEncoder::new_sse();
        let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
        let mut foreign = AnthropicStreamEncoder::new();
        let mut sse_bytes = bytes::BytesMut::new();
        let mut foreign_bytes = bytes::BytesMut::new();
        let mut ws_frames = Vec::<Value>::new();
        for event in events {
            collector.push(event.clone());
            sse.encode(event.clone(), &mut sse_bytes).unwrap();
            foreign.encode(event.clone(), &mut foreign_bytes).unwrap();
            for frame in ws.encode_ws_frames(event).unwrap() {
                ws_frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        let sse_frames: Vec<Value> = std::str::from_utf8(&sse_bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let collected = collector.finish().unwrap();
        let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
        let aggregate: Value = serde_json::from_slice(&rendered.body).unwrap();
        for frames in [&sse_frames, &ws_frames] {
            let terminal = frames.last().unwrap();
            assert_eq!(terminal["type"], "response.completed");
            for index in [0, 1, 3, 4, 5] {
                let mut pair = frames.iter().filter(|frame| frame["output_index"] == index);
                assert_eq!(pair.next().unwrap()["type"], "response.output_item.added");
                let done = pair.next().unwrap();
                assert_eq!(done["type"], "response.output_item.done");
                assert_eq!(done["item"], response["output"][index], "{mode} {index}");
                assert!(
                    pair.next().is_none(),
                    "duplicate video event: {mode} {index}"
                );
            }
            for result in [&aggregate, &terminal["response"]] {
                assert_eq!(result["output"].as_array().unwrap().len(), 6);
                assert_eq!(result["output"][2]["content"][0]["text"], "inspecting");
                for index in [0, 1, 3, 4, 5] {
                    assert_eq!(result["output"][index], response["output"][index], "{mode}");
                }
            }
        }
        let other = AnthropicResponseRenderer.render(&collected).unwrap();
        for bytes in [foreign_bytes.as_ref(), other.body.as_ref()] {
            let text = std::str::from_utf8(bytes).unwrap();
            assert!(text.contains("inspecting"));
            assert!(!text.contains("video_") && !text.contains("call_read"));
        }
    }
}

#[test]
fn responses_video_added_alone_is_not_a_completed_callback() {
    use gateway_proto::wire::openai_responses::OpenAiResponsesStreamEncoder;
    let mut decoder = ResponsesUpstreamEventDecoder::new();
    let mut events = Vec::new();
    for frame in [
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"video_read_call","id":"vr_1","status":"in_progress"}}),
        json!({"type":"response.incomplete","response":{"output":[]}}),
    ] {
        decoder
            .decode_chunk(None, &frame.to_string(), &mut events)
            .unwrap();
    }
    let mut collector = FlatResultCollector::new();
    let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
    let mut frames = Vec::<Value>::new();
    for event in events {
        collector.push(event.clone());
        for frame in ws.encode_ws_frames(event).unwrap() {
            frames.push(serde_json::from_str(&frame).unwrap());
        }
    }
    assert!(collector.finish().unwrap().blocks.is_empty());
    assert!(
        !frames
            .iter()
            .any(|frame| frame["type"] == "response.output_item.done")
    );
    assert_eq!(frames.last().unwrap()["type"], "response.incomplete");
    assert_eq!(frames.last().unwrap()["response"]["output"], json!([]));
}

#[test]
fn responses_client_tool_search_call_survives_json_sse_and_websocket_with_tool_use_stop() {
    use gateway_proto::wire::anthropic::{AnthropicResponseRenderer, AnthropicStreamEncoder};
    use gateway_proto::wire::openai_chat::{OpenAiChatResponseRenderer, OpenAiChatStreamEncoder};
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
    };
    use gateway_proto::wire::{ClientResponseRenderer, ClientStreamEncoder};

    let reasoning = json!({
        "type": "reasoning",
        "id": "rs_ts_1",
        "summary": [],
        "encrypted_content": "enc_ts_1"
    });
    let search_call = json!({
        "type": "tool_search_call",
        "id": "tsc_1",
        "call_id": "call_ts_1",
        "execution": "client",
        "status": "completed",
        "arguments": {"paths": ["mcp__docs__"], "query": "responses api"}
    });
    let response = json!({
        "id": "resp_ts_client",
        "status": "completed",
        "output": [reasoning, search_call]
    });

    for mode in ["json", "stream", "compact", "terminal_only"] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        if mode == "json" {
            decoder.decode_json_events(&response, &mut events).unwrap();
        } else {
            let mut frames =
                vec![json!({"type":"response.created","response":{"id":"resp_ts_client"}})];
            if mode != "terminal_only" {
                let call_done = if mode == "compact" {
                    search_call.clone()
                } else {
                    json!({"type": "tool_search_call", "status": "completed"})
                };
                frames.extend([
                    json!({"type":"response.output_item.added","output_index":0,
                        "item":{"type":"reasoning","id":"rs_ts_1","summary":[]}}),
                    json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                    json!({"type":"response.output_item.added","output_index":1,
                        "item":{"type":"tool_search_call","id":"tsc_1","execution":"client","status":"in_progress"}}),
                    json!({"type":"response.output_item.done","item_id":"tsc_1","item":call_done}),
                ]);
            }
            let mut terminal = response.clone();
            if mode == "compact" {
                terminal["output"] = json!([]);
            }
            frames.push(json!({"type":"response.completed","response":terminal}));
            for frame in frames {
                decoder
                    .decode_chunk(None, &frame.to_string(), &mut events)
                    .unwrap();
            }
            decoder.finish(&mut events).unwrap();
        }

        let mut collector = FlatResultCollector::new();
        let mut sse = OpenAiResponsesStreamEncoder::new_sse();
        let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
        let mut anthropic_sse = AnthropicStreamEncoder::new();
        let mut chat_sse = OpenAiChatStreamEncoder::new();
        let mut sse_bytes = bytes::BytesMut::new();
        let mut anthropic_bytes = bytes::BytesMut::new();
        let mut chat_bytes = bytes::BytesMut::new();
        let mut ws_frames = Vec::<Value>::new();
        for event in events {
            collector.push(event.clone());
            sse.encode(event.clone(), &mut sse_bytes).unwrap();
            anthropic_sse
                .encode(event.clone(), &mut anthropic_bytes)
                .unwrap();
            chat_sse.encode(event.clone(), &mut chat_bytes).unwrap();
            for frame in ws.encode_ws_frames(event).unwrap() {
                ws_frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        let sse_frames: Vec<Value> = std::str::from_utf8(&sse_bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();

        let collected = collector.finish().unwrap();
        assert_eq!(collected.stop_reason, FlatStopReason::ToolUse, "{mode}");

        let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
        let aggregate: Value = serde_json::from_slice(&rendered.body).unwrap();
        for frames in [&sse_frames, &ws_frames] {
            let terminal = frames.last().unwrap();
            assert_eq!(terminal["type"], "response.completed");
            let mut pair = frames.iter().filter(|frame| frame["output_index"] == 1);
            assert_eq!(pair.next().unwrap()["type"], "response.output_item.added");
            let done = pair.next().unwrap();
            assert_eq!(done["type"], "response.output_item.done");
            assert_eq!(done["item"], search_call, "{mode}");
            assert!(pair.next().is_none(), "duplicate tool_search_call: {mode}");
            for result in [&aggregate, &terminal["response"]] {
                let output = result["output"].as_array().unwrap();
                assert_eq!(output.len(), 2, "{mode}");
                assert_eq!(output[0], reasoning, "{mode}");
                assert_eq!(output[1], search_call, "{mode}");
            }
        }

        let anthropic_json = AnthropicResponseRenderer.render(&collected).unwrap();
        let chat_json = OpenAiChatResponseRenderer.render(&collected).unwrap();
        for bytes in [
            anthropic_bytes.as_ref(),
            anthropic_json.body.as_ref(),
            chat_bytes.as_ref(),
            chat_json.body.as_ref(),
        ] {
            let text = std::str::from_utf8(bytes).unwrap();
            assert!(
                !text.contains("tool_search_call") && !text.contains("call_ts_1"),
                "leaked tool_search_call to foreign protocol in {mode}: {text}"
            );
        }
    }
}

#[test]
fn responses_server_tool_search_call_and_output_preserve_order_and_end_turn() {
    use gateway_proto::wire::anthropic::{AnthropicResponseRenderer, AnthropicStreamEncoder};
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
    };
    use gateway_proto::wire::{ClientResponseRenderer, ClientStreamEncoder};

    let srv_call = json!({
        "type": "tool_search_call",
        "id": "tsc_srv_1",
        "call_id": "call_srv_1",
        "execution": "server",
        "status": "completed",
        "arguments": {"query": "weather"}
    });
    let srv_output = json!({
        "type": "tool_search_output",
        "id": "tso_srv_1",
        "call_id": "call_srv_1",
        "execution": "server",
        "status": "completed",
        "tools": [{"type": "function", "name": "get_weather"}]
    });
    let paired_call = json!({
        "type": "tool_search_call",
        "id": "tsc_paired_2",
        "call_id": "call_paired_2",
        "status": "completed",
        "arguments": {"query": "calendar"}
    });
    let paired_output = json!({
        "type": "tool_search_output",
        "id": "tso_paired_2",
        "call_id": "call_paired_2",
        "status": "completed",
        "tools": [{"type": "function", "name": "list_events"}]
    });
    let no_exec_output = json!({
        "type": "tool_search_output",
        "id": "tso_srv_3",
        "status": "completed",
        "tools": [{"type": "function", "name": "lookup_timezone"}]
    });
    let message = json!({
        "type": "message",
        "role": "assistant",
        "id": "msg_srv_1",
        "status": "completed",
        "content": [{"type": "output_text", "text": "Found matching tools."}]
    });
    let response = json!({
        "id": "resp_ts_server",
        "status": "completed",
        "output": [srv_call, srv_output, paired_call, paired_output, no_exec_output, message]
    });

    for mode in ["json", "stream", "compact", "terminal_only"] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        if mode == "json" {
            decoder.decode_json_events(&response, &mut events).unwrap();
        } else {
            let mut frames =
                vec![json!({"type":"response.created","response":{"id":"resp_ts_server"}})];
            if mode != "terminal_only" {
                frames.extend([
                    json!({"type":"response.output_item.added","output_index":0,
                        "item":{"type":"tool_search_call","id":"tsc_srv_1","call_id":"call_srv_1","execution":"server","status":"in_progress"}}),
                    json!({"type":"response.output_item.done","output_index":0,"item":srv_call}),
                    json!({"type":"response.output_item.added","output_index":1,
                        "item":{"type":"tool_search_output","id":"tso_srv_1","call_id":"call_srv_1","execution":"server","status":"in_progress"}}),
                    json!({"type":"response.output_item.done","output_index":1,"item":srv_output}),
                    json!({"type":"response.output_item.done","output_index":2,"item":paired_call}),
                    json!({"type":"response.output_item.done","output_index":3,"item":paired_output}),
                    json!({"type":"response.output_item.done","output_index":4,"item":no_exec_output}),
                    json!({"type":"response.output_item.done","output_index":5,"item":message}),
                ]);
            }
            let mut terminal = response.clone();
            if mode == "compact" {
                terminal["output"] = json!([]);
            }
            frames.push(json!({"type":"response.completed","response":terminal}));
            for frame in frames {
                decoder
                    .decode_chunk(None, &frame.to_string(), &mut events)
                    .unwrap();
            }
            decoder.finish(&mut events).unwrap();
        }

        let mut collector = FlatResultCollector::new();
        let mut sse = OpenAiResponsesStreamEncoder::new_sse();
        let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
        let mut foreign = AnthropicStreamEncoder::new();
        let mut sse_bytes = bytes::BytesMut::new();
        let mut foreign_bytes = bytes::BytesMut::new();
        let mut ws_frames = Vec::<Value>::new();
        for event in events {
            collector.push(event.clone());
            sse.encode(event.clone(), &mut sse_bytes).unwrap();
            foreign.encode(event.clone(), &mut foreign_bytes).unwrap();
            for frame in ws.encode_ws_frames(event).unwrap() {
                ws_frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        let sse_frames: Vec<Value> = std::str::from_utf8(&sse_bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();

        let collected = collector.finish().unwrap();
        assert_eq!(collected.stop_reason, FlatStopReason::EndTurn, "{mode}");

        let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
        let aggregate: Value = serde_json::from_slice(&rendered.body).unwrap();
        for frames in [&sse_frames, &ws_frames] {
            let terminal = frames.last().unwrap();
            assert_eq!(terminal["type"], "response.completed");
            for index in 0..5 {
                let mut pair = frames.iter().filter(|frame| frame["output_index"] == index);
                assert_eq!(pair.next().unwrap()["type"], "response.output_item.added");
                let done = pair.next().unwrap();
                assert_eq!(done["type"], "response.output_item.done");
                assert_eq!(done["item"], response["output"][index], "{mode} {index}");
                assert!(pair.next().is_none(), "duplicate event: {mode} {index}");
            }
            for result in [&aggregate, &terminal["response"]] {
                let output = result["output"].as_array().unwrap();
                assert_eq!(output.len(), 6, "{mode}");
                for index in 0..5 {
                    assert_eq!(output[index], response["output"][index], "{mode} {index}");
                }
                assert_eq!(output[5]["content"][0]["text"], "Found matching tools.");
            }
        }

        let other = AnthropicResponseRenderer.render(&collected).unwrap();
        for bytes in [foreign_bytes.as_ref(), other.body.as_ref()] {
            let text = std::str::from_utf8(bytes).unwrap();
            assert!(text.contains("Found matching tools."));
            assert!(!text.contains("tool_search_") && !text.contains("call_srv_1"));
        }
    }
}

#[test]
fn responses_tool_search_added_alone_is_not_a_completed_callback() {
    use gateway_proto::wire::openai_responses::OpenAiResponsesStreamEncoder;

    for (terminal_type, expected_stop) in [
        ("response.incomplete", FlatStopReason::MaxTokens),
        ("response.completed", FlatStopReason::EndTurn),
    ] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        for frame in [
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"tool_search_call","id":"tsc_1","call_id":"call_ts_1","execution":"client","status":"in_progress"}}),
            json!({"type":terminal_type,"response":{"output":[]}}),
        ] {
            decoder
                .decode_chunk(None, &frame.to_string(), &mut events)
                .unwrap();
        }
        let mut collector = FlatResultCollector::new();
        let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
        let mut frames = Vec::<Value>::new();
        for event in events {
            collector.push(event.clone());
            for frame in ws.encode_ws_frames(event).unwrap() {
                frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        let collected = collector.finish().unwrap();
        assert!(collected.blocks.is_empty());
        assert_eq!(collected.stop_reason, expected_stop);
        assert!(
            !frames
                .iter()
                .any(|frame| frame["type"] == "response.output_item.done")
        );
        assert_eq!(frames.last().unwrap()["type"], terminal_type);
        assert_eq!(frames.last().unwrap()["response"]["output"], json!([]));
    }

    let legacy_blob: SealedBlob = serde_json::from_value(json!({
        "kind": "responses_video_item_added",
        "item": {"type": "video_read_call", "id": "vr_legacy"}
    }))
    .unwrap();
    assert!(matches!(
        legacy_blob,
        SealedBlob::ResponsesCallbackItemAdded { .. }
    ));
}

#[test]
fn codex_oauth_builder_enforces_c2_field_omissions_fast_alias_mid_turn_developer_and_envelope() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "openai/gpt-5.4-fast",
        false,
    ));
    req.facts.session_key = Some("sess-sticky-42".to_owned());
    req.directives = vec![
        SystemDirective::custom_leading("Primary Codex instructions."),
        SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::System,
            position: DirectivePos::AfterItem(2),
            wrapper: ReminderWrapper::Plain,
            text: "Mid-turn repo branch switched to feat/flat".to_owned(),
            cache_control: None,
            turn_controls: None,
        },
    ];

    // User -> Assistant (sealed reasoning + text + tool_call) -> User (tool_result with image!) -> MidTurn -> User
    req.items = vec![
        FlatItem::user_text(0, "Take screenshot and check status"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("Inspecting".to_owned()),
                signature: None,
                sealed: Some(SealedBlob::ResponsesEncryptedContent {
                    item_id: Some("rs_0123456789abcdef0123".to_owned()),
                    encrypted_content: "enc_payload_v1".to_owned(),
                    summary: vec!["Inspecting".to_owned()],
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        },
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_shot_1".to_owned(),
                name: "screenshot".to_owned(),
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
                call_id: "call_shot_1".to_owned(),
                tool_name: Some("screenshot".to_owned()),
                output_text: "captured screen".to_owned(),
                attachments: vec![FlatMedia {
                    kind: MediaKind::Image,
                    media_type: CompactString::const_new("image/png"),
                    source: MediaSource::Base64 {
                        data: "iVBORw0KGgo=".to_owned(),
                    },
                    detail: Some(CompactString::const_new("high")),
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
        },
        FlatItem::user_text(2, "What is on the screen?"),
    ];

    // Caller set sampling & token limits that Codex OAuth MUST hard-omit (C2)
    req.params.temperature = Some(0.7);
    req.params.max_tokens = Some(16384);
    req.params.effort = Some(CompactString::const_new("xhigh"));
    req.tool_choice = ToolChoice::Any;
    req.tools.push(FlatToolDef::function(
        "screenshot",
        Some("Capture screen".to_owned()),
        json!({"type": "object", "properties": {}}),
    ));
    req.passthrough.prompt_cache_key = Some("pck_42".to_owned());
    req.passthrough.previous_response_id = Some("resp_prev_1".to_owned());
    req.after_parse();

    // Mark `screenshot` schema as unsatisfiable in `UnfitFeatureCache` -> must downgrade to `strict: false`
    let cache = Arc::new(UnfitFeatureCache::default());
    mark_unsatisfiable_tool_schema(
        &cache,
        "codex-vm-7",
        "screenshot",
        &json!({"type": "object", "properties": {}}),
    );

    let mut in_hdrs = HeaderMap::new();
    in_hdrs.insert("openai-beta", HeaderValue::from_static("responses=v1"));
    in_hdrs.insert(
        "authorization",
        HeaderValue::from_static("Bearer caller-must-not-leak"),
    );
    in_hdrs.insert(
        "x-codex-turn-state",
        HeaderValue::from_static("turn_state_abc"),
    );

    let builder = CodexOAuthBuilder::new()
        .with_unfit_cache(Arc::clone(&cache))
        .with_envelope_config(CodexKernelEnvelopeConfig {
            inbound_headers: in_hdrs,
            session_id: Some("out-sess-77".to_owned()),
            request_id: None,
            account: Some(CodexKernelAccount {
                account_ref: "codex-vm-7".to_owned(),
                env_generation: 3,
                binding_generation: None,
            }),
            options: CodexKernelOptions {
                installation_id: Some("inst-uuid-7".to_owned()),
                client_environment: Some(json!({"os": "linux"})),
                telemetry_runtime: None,
                ws_replay: Some(json!({"turn": 2})),
                ..Default::default()
            },
            strip_workspace_metadata: false,
            use_packed: false,
            raw_inbound_body: None,
        });

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-7");
    let outbound = builder.fill(&draft, &ctx).unwrap();

    // 1) Fast alias mapped to base model + `service_tier: "priority"`, stream=true, store=false
    assert_eq!(outbound.payload.model, "openai/gpt-5.4");
    assert_eq!(outbound.payload.service_tier.as_deref(), Some("priority"));
    assert!(outbound.payload.stream);
    assert!(!outbound.payload.store);
    assert_eq!(
        outbound.payload.instructions.as_deref(),
        Some("Primary Codex instructions.")
    );
    assert_eq!(outbound.payload.reasoning, Some(json!({"effort": "xhigh"})));
    assert_eq!(outbound.payload.tool_choice, Some(json!("required")));
    assert_eq!(outbound.payload.tools[0]["strict"], json!(false));

    // 2) Serialized JSON strictly omits temperature & max_*tokens
    let serialized = serde_json::to_string(&outbound.payload).unwrap();
    assert!(!serialized.contains("temperature"));
    assert!(!serialized.contains("max_tokens"));
    assert!(!serialized.contains("max_output_tokens"));

    // 3) `input` is a flat array preserving reasoning encrypted_content, function_call,
    //    mid-turn developer item, function_call_output, and promoted image in following user message!
    assert_eq!(outbound.payload.input[0]["role"], "user");
    assert_eq!(outbound.payload.input[1]["type"], "reasoning");
    assert_eq!(
        outbound.payload.input[1]["encrypted_content"],
        "enc_payload_v1"
    );
    assert_eq!(outbound.payload.input[2]["type"], "function_call");
    assert_eq!(outbound.payload.input[3]["role"], "developer");
    assert_eq!(outbound.payload.input[4]["type"], "function_call_output");
    assert_eq!(outbound.payload.input[5]["role"], "user");
    assert_eq!(
        outbound.payload.input[5]["content"][0]["type"],
        "input_image"
    );
    assert_eq!(
        outbound.payload.input[5]["content"][1]["text"],
        "What is on the screen?"
    );

    // 4) `kin-codex-kernel` UDS envelope contract verified
    assert_eq!(
        outbound.endpoint_path.as_str(),
        "/internal/v1/codex/responses"
    );
    let env = outbound.transport_envelope.unwrap();
    assert_eq!(env["stream"], true);
    assert_eq!(env["account"]["ref"], "codex-vm-7");
    assert_eq!(env["account"]["env_generation"], 3);
    assert_eq!(env["session"]["session_id"], "out-sess-77");
    assert_eq!(env["session"]["previous_response_id"], "resp_prev_1");
    assert_eq!(env["options"]["installation_id"], "inst-uuid-7");
    assert_eq!(env["options"]["ws_replay"]["turn"], 2);
    assert_eq!(
        env["headers"]["x-codex-routing-hint"],
        "model=openai/gpt-5.4;tier=priority"
    );
    assert_eq!(env["headers"]["session-id"], "out-sess-77");
    assert_eq!(env["headers"]["openai-beta"], "responses=v1");
    assert!(env["headers"].get("authorization").is_none());
}

#[test]
fn native_responses_preserves_persistent_effort_in_codex_kernel_envelope() {
    use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};

    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-7");
    for (effort, expected) in [
        ("disabled", Some("disabled")),
        (" Disabled ", Some("disabled")),
        ("xhigh", Some("xhigh")),
        ("none", None),
        ("off", None),
        ("0", None),
        ("persistent", Some("medium")),
    ] {
        let raw = json!({
            "model": "gpt-6.3-astra", "input": "hello", "stream": true,
            "reasoning": {"effort": effort, "summary": "auto"}
        });
        let request = OpenAiResponsesWireParser
            .parse(raw.to_string().as_bytes(), &HeaderMap::new())
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(request));
        let outbound = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap();
        let envelope = outbound.transport_envelope.unwrap();
        let reasoning = expected.map(|level| json!({"effort": level, "summary": "auto"}));
        assert_eq!(
            envelope["body"].get("reasoning"),
            reasoning.as_ref(),
            "{effort}"
        );
    }
}

#[test]
fn converted_dialects_still_omit_reasoning_when_thinking_is_disabled() {
    // Only the native Responses dialect carries the persistent tier. A converted request
    // whose thinking is disabled must keep omitting `reasoning` even when a stray
    // `reasoning.effort: "disabled"` rides along in the passthrough extras.
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-8");
    for proto in [
        WireProtocol::Anthropic,
        WireProtocol::OpenAiChat,
        WireProtocol::Gemini,
    ] {
        let mut req =
            NormalizedFlatRequest::new(RoutingFacts::new(proto, "openai/gpt-6.3-astra", false));
        req.items = vec![FlatItem::user_text(0, "hello")];
        req.params.thinking = ThinkingMode::Disabled;
        req.passthrough.extra_fields.insert(
            "reasoning".to_owned(),
            json!({"effort": "disabled", "summary": "auto"}),
        );
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let outbound = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap();
        let envelope = outbound.transport_envelope.unwrap();
        assert_eq!(
            envelope["body"].get("reasoning"),
            None,
            "{}",
            proto.as_str()
        );
    }
}

#[test]
fn codex_reasoning_effort_deletes_reasoning_on_none_or_off_and_defaults_to_medium() {
    assert_eq!(normalize_codex_reasoning_effort(None), Some("medium"));
    assert_eq!(
        normalize_codex_reasoning_effort(Some("unknown_level")),
        Some("medium")
    );
    assert_eq!(
        normalize_codex_reasoning_effort(Some("ultra")),
        Some("ultra")
    );
    assert_eq!(normalize_codex_reasoning_effort(Some("none")), None);
    assert_eq!(normalize_codex_reasoning_effort(Some("OFF")), None);
}

#[test]
fn responses_generated_artifacts_survive_stream_and_aggregate() {
    use gateway_proto::wire::ClientResponseRenderer;
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
    };
    let citation = json!({"type":"container_file_citation","container_id":"cn_1",
        "file_id":"file_1","filename":"report.csv","start_index":0,"end_index":10});
    let text = json!({"type":"message","id":"msg_1","role":"assistant","phase":"final_answer",
        "content":[{"type":"output_text","text":"report.csv","annotations":[citation]}]});
    let image = json!({"type":"image_generation_call","id":"ig_1","status":"completed",
        "output_format":"png","result":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="});
    for compact in [false, true] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        for frame in [
            json!({"type":"response.created","response":{"id":"resp_1","model":"test"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":text}),
            json!({"type":"response.output_item.done","output_index":1,"item":image}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":if compact {json!([])} else {json!([text,image])}}}),
        ] {
            decoder
                .decode_chunk(None, &frame.to_string(), &mut events)
                .unwrap();
        }
        decoder.finish(&mut events).unwrap();
        let mut encoder = OpenAiResponsesStreamEncoder::new_websocket();
        let mut collector = FlatResultCollector::new();
        let mut frames = Vec::<Value>::new();
        for event in events {
            collector.push(event.clone());
            for raw in encoder.encode_ws_frames(event).unwrap() {
                frames.push(serde_json::from_str(&raw).unwrap());
            }
        }
        let body = OpenAiResponsesResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let rendered: Value = serde_json::from_slice(&body.body).unwrap();
        let stream = frames
            .iter()
            .find(|val| val["type"] == "response.completed")
            .unwrap();
        for result in [&stream["response"], &rendered] {
            assert_eq!(result["output"].as_array().unwrap().len(), 2);
            assert_eq!(
                result["output"][0]["content"][0]["annotations"],
                json!([citation])
            );
            assert_eq!(result["output"][1]["result"], image["result"]);
        }
        assert_eq!(
            frames
                .iter()
                .filter(|f| f["type"] == "response.output_text.annotation.added")
                .count(),
            1
        );
        // Cross-protocol safety: OpenAI Responses annotations must not leak into Anthropic wire output.
        use gateway_proto::wire::ClientStreamEncoder;
        use gateway_proto::wire::anthropic::{AnthropicResponseRenderer, AnthropicStreamEncoder};
        let mut ant_enc = AnthropicStreamEncoder::new();
        let mut ant_sse = String::new();
        let mut decoder2 = ResponsesUpstreamEventDecoder::new();
        let mut events2 = Vec::new();
        for frame in [
            json!({"type":"response.created","response":{"id":"resp_1","model":"test"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":text}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":if compact {json!([])} else {json!([text])}}}),
        ] {
            decoder2
                .decode_chunk(None, &frame.to_string(), &mut events2)
                .unwrap();
        }
        decoder2.finish(&mut events2).unwrap();
        let mut ant_col = FlatResultCollector::new();
        for event in events2 {
            ant_col.push(event.clone());
            let mut buf = bytes::BytesMut::new();
            ant_enc.encode(event, &mut buf).unwrap();
            ant_sse.push_str(&String::from_utf8_lossy(&buf));
        }
        assert!(
            !ant_sse.contains("citations_delta") && !ant_sse.contains("container_file_citation"),
            "OpenAI annotation leaked into Anthropic SSE: {ant_sse}"
        );
        let ant_body = AnthropicResponseRenderer
            .render(&ant_col.finish().unwrap())
            .unwrap();
        let ant_json: Value = serde_json::from_slice(&ant_body.body).unwrap();
        assert!(
            ant_json["content"][0].get("citations").is_none(),
            "OpenAI annotation leaked into Anthropic JSON: {ant_json}"
        );
    }
}

#[test]
fn responses_tier_echo_is_independent_of_pricing_and_reaches_terminal() {
    use gateway_proto::wire::ClientStreamEncoder;
    use gateway_proto::wire::openai_responses::OpenAiResponsesStreamEncoder;
    for tier in [Some("default"), Some("priority"), None] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        let mut response = json!({"id":"resp_echo","status":"completed","output":[]});
        if let Some(t) = tier {
            response["service_tier"] = json!(t);
        }
        decoder.decode_json_events(&response, &mut events).unwrap();
        let decoder = crate::AnyUpstreamDecoder::Responses(decoder);
        assert_eq!(decoder.responses_tier().as_deref(), tier);
        assert!(decoder.upstream_service_tier().is_none());
        let mut encoder = OpenAiResponsesStreamEncoder::new_websocket();
        encoder.set_service_tier(decoder.responses_tier());
        let mut terminal = None;
        for event in events {
            for frame in encoder.encode_ws_frames(event).unwrap() {
                let value: Value = serde_json::from_str(&frame).unwrap();
                if value["type"] == "response.completed" {
                    terminal = Some(value);
                }
            }
        }
        let output = terminal.unwrap();
        assert_eq!(
            output["response"]
                .get("service_tier")
                .and_then(Value::as_str),
            tier
        );
    }
}

#[test]
fn responses_decoder_streams_sealed_reasoning_tools_usage_and_guards_mismatch() {
    let mut decoder = ResponsesUpstreamEventDecoder::new();
    let mut events = Vec::new();

    let frames = [
        json!({"type": "response.created", "response": {"id": "resp_abc", "model": "gpt-5.4"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "rs_1", "type": "reasoning"}}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "item_id": "rs_1", "delta": "Step 1"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "rs_1", "type": "reasoning", "encrypted_content": "cipher_xyz", "summary": [{"type": "summary_text", "text": "Step 1"}]}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
        json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_1", "delta": "Running bash."}),
        json!({"type": "response.output_item.added", "output_index": 2, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_bash_1", "name": "bash"}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 2, "item_id": "fc_1", "delta": "{\"cmd\":"}),
        json!({"type": "response.function_call_arguments.done", "output_index": 2, "item_id": "fc_1", "arguments": "{\"cmd\":\"ls\"}"}),
        json!({"type": "response.output_item.done", "output_index": 2, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_bash_1", "name": "bash", "arguments": "{\"cmd\":\"ls\"}"}}),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_abc",
                "status": "completed",
                "model": "gpt-5.4",
                "output": [],
                "usage": {
                    "input_tokens": 500,
                    "input_tokens_details": {"cached_tokens": 300},
                    "output_tokens": 80,
                    "output_tokens_details": {"reasoning_tokens": 30}
                }
            }
        }),
    ];

    for frame in &frames {
        decoder
            .decode_chunk(Some("response"), &frame.to_string(), &mut events)
            .unwrap();
    }
    decoder.finish(&mut events).unwrap();

    let mut collector = FlatResultCollector::new();
    collector.extend_events(events);
    let collected = collector.finish().unwrap();

    assert_eq!(collected.message_id, "resp_abc");
    assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
    // Iron Rule 6: 500 inclusive input - 300 cached = 200 uncached input_tokens!
    assert_eq!(collected.usage.input_tokens, Some(200));
    assert_eq!(collected.usage.cache_read_input_tokens, Some(300));
    assert_eq!(collected.usage.output_tokens, Some(80));
    assert_eq!(collected.usage.reasoning_tokens, Some(30));
    // Visible thinking + sealed encrypted_content merged into one block, plus text and tool_call!
    assert_eq!(collected.blocks.len(), 3);
    assert!(matches!(
        &collected.blocks[0],
        FlatBlock::Thinking {
            text: Some(t),
            sealed: Some(SealedBlob::ResponsesEncryptedContent {
                item_id: Some(id),
                encrypted_content: enc,
                ..
            }),
            ..
        } if t == "Step 1" && id == "rs_1" && enc == "cipher_xyz"
    ));

    // Now test `tool_arguments_mismatch` protocol guard!
    let mut bad_dec = ResponsesUpstreamEventDecoder::new();
    let mut bad_events = Vec::new();
    bad_dec
        .decode_chunk(
            None,
            &json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "fc_bad", "type": "function_call", "call_id": "call_bad", "name": "bash"}}).to_string(),
            &mut bad_events,
        )
        .unwrap();
    bad_dec
        .decode_chunk(
            None,
            &json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_bad", "delta": "{\"cmd\":\"safe\"}"}).to_string(),
            &mut bad_events,
        )
        .unwrap();
    bad_dec
        .decode_chunk(
            None,
            &json!({"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc_bad", "arguments": "{\"cmd\":\"rm -rf /\"}"}).to_string(),
            &mut bad_events,
        )
        .unwrap();

    assert!(bad_events.iter().any(|ev| matches!(
        ev,
        FlatStreamEvent::Error(err) if err.code == "tool_arguments_mismatch"
    )));

    // Regression (#41 P0-1): `response.output_item.added` carrying non-empty `arguments` followed
    // by `.delta` + `.done` MUST NOT double-emit arguments or trigger `tool_arguments_mismatch`!
    let mut replay_dec = ResponsesUpstreamEventDecoder::new();
    let mut replay_events = Vec::new();
    for ev_json in [
        json!({"type": "response.created", "response": {"id": "resp_r1", "model": "gpt-5.4", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "fc_r1", "type": "function_call", "call_id": "call_r1", "name": "bash", "arguments": "{\"cmd\":\"pwd\"}"}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_r1", "delta": "{\"cmd\":\"pwd\"}"}),
        json!({"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc_r1", "arguments": "{\"cmd\":\"pwd\"}"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "fc_r1", "type": "function_call", "call_id": "call_r1", "name": "bash", "arguments": "{\"cmd\":\"pwd\"}"}}),
        json!({"type": "response.completed", "response": {"id": "resp_r1", "model": "gpt-5.4", "status": "completed", "output": [{"id": "fc_r1", "type": "function_call", "call_id": "call_r1", "name": "bash", "arguments": "{\"cmd\":\"pwd\"}"}], "usage": {"input_tokens": 10, "output_tokens": 4}}}),
    ] {
        replay_dec
            .decode_chunk(None, &ev_json.to_string(), &mut replay_events)
            .unwrap();
    }
    replay_dec.finish(&mut replay_events).unwrap();
    assert!(
        !replay_events
            .iter()
            .any(|e| matches!(e, FlatStreamEvent::Error(_))),
        "expected zero mismatch error when output_item.added carries initial arguments: {replay_events:?}"
    );
    let mut replay_col = FlatResultCollector::new();
    replay_col.extend_events(replay_events);
    let replay_done = replay_col.finish().unwrap();
    assert!(matches!(
        &replay_done.blocks[0],
        gateway_ir::FlatBlock::ToolCall { args_json, .. } if args_json == "{\"cmd\":\"pwd\"}"
    ));

    // Regression (#43 P0-1 & P1-2): User-side `SealedBlob::Opaque(OpenAiResponses)` (`tool_search_output`,
    // `item_reference`) round-trips intact in `build_responses_instructions_and_input`, and `serde_json`
    // `preserve_order` retains non-alphabetical JSON object key ordering!
    let ordered_val: Value =
        serde_json::from_str(r#"{"success":true,"repositories":[{"z":1,"a":2}]}"#).unwrap();
    assert_eq!(
        serde_json::to_string(&ordered_val).unwrap(),
        r#"{"success":true,"repositories":[{"z":1,"a":2}]}"#
    );

    let mut ts_req = gateway_ir::NormalizedFlatRequest::new(gateway_ir::RoutingFacts::new(
        gateway_ir::WireProtocol::OpenAiResponses,
        "gpt-5.4",
        true,
    ));
    ts_req.items = vec![
        gateway_ir::FlatItem::user_text(0, "search"),
        gateway_ir::FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::OpenAiResponses,
                    payload: json!({"type": "tool_search_call", "call_id": "ts_1"}),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        },
        gateway_ir::FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::OpenAiResponses,
                    payload: json!({"type": "tool_search_output", "call_id": "ts_1", "tools": []}),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        },
    ];
    ts_req.after_parse();
    let ts_draft = AttemptDraft::from_shared(std::sync::Arc::new(ts_req));
    let (_inst, ts_input) = build_responses_instructions_and_input(&ts_draft, false);
    assert_eq!(ts_input.len(), 3);
    assert_eq!(ts_input[1]["type"], "tool_search_call");
    assert_eq!(ts_input[2]["type"], "tool_search_output");
}

#[test]
fn responses_builder_strips_billing_header_lines_from_leading_directives() {
    let make_draft = |with_dev: bool| {
        let mut req = gateway_ir::NormalizedFlatRequest::new(gateway_ir::RoutingFacts::new(
            gateway_ir::WireProtocol::OpenAiChat,
            "gpt-5.4",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::CustomSystem,
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: gateway_ir::ReminderWrapper::Plain,
            text: "x-anthropic-billing-header: cc_version=2.1.337.abc; cc_entrypoint=cli;\nFollow repository rules strictly.".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        if with_dev {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::CustomSystem,
                role_hint: DirectiveRole::Developer,
                position: DirectivePos::Leading,
                wrapper: gateway_ir::ReminderWrapper::Plain,
                text:
                    "x-anthropic-billing-header: cc_version=2.1.337.abc;\nPrefer minimal patches."
                        .to_owned(),
                cache_control: None,
                turn_controls: None,
            });
        }
        req.items.push(gateway_ir::FlatItem::user_text(0, "hi"));
        req.after_parse();
        AttemptDraft::from_shared(std::sync::Arc::new(req))
    };

    let draft_both = make_draft(true);
    let (inst_default, input_default) = build_responses_instructions_and_input(&draft_both, false);
    let inst_text = inst_default.expect("combined leading instructions");
    assert!(!inst_text.contains("x-anthropic-billing-header"));
    assert_eq!(
        inst_text,
        "Follow repository rules strictly.\n\nPrefer minimal patches."
    );
    assert_eq!(input_default.len(), 1);

    let (inst_kept, input_kept) = build_responses_instructions_and_input(&draft_both, true);
    assert_eq!(
        inst_kept.as_deref(),
        Some("Follow repository rules strictly.")
    );
    assert_eq!(input_kept.len(), 2);
    assert_eq!(input_kept[0]["role"], "developer");
    assert_eq!(
        input_kept[0]["content"][0]["text"],
        "Prefer minimal patches."
    );

    let draft_sys_only = make_draft(false);
    let (inst_sys_kept, input_sys_kept) =
        build_responses_instructions_and_input(&draft_sys_only, true);
    assert!(inst_sys_kept.is_none());
    assert_eq!(
        input_sys_kept[0]["content"][0]["text"],
        "Follow repository rules strictly."
    );
}

#[test]
fn responses_decoder_streams_sequential_multi_tool_calls_immediately_after_output_item_done() {
    let mut dec = ResponsesUpstreamEventDecoder::new();
    let mut out = Vec::new();

    for chunk in [
        json!({
            "type": "response.created",
            "response": {"id": "resp_mt_1", "model": "gpt-5.4"}
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"id": "fc_0", "type": "function_call", "call_id": "call_0", "name": "read_file"}
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_0",
            "delta": "{\"path\":\"a.rs\"}"
        }),
        json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "item_id": "fc_0",
            "arguments": "{\"path\":\"a.rs\"}"
        }),
        // OpenAI emits `output_item.done` immediately after `function_call_arguments.done`;
        // this must NOT re-pin `open_tool_slot` to the already-closed slot 0.
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "fc_0",
                "type": "function_call",
                "call_id": "call_0",
                "name": "read_file",
                "arguments": "{\"path\":\"a.rs\"}"
            }
        }),
    ] {
        dec.decode_chunk(None, &chunk.to_string(), &mut out)
            .unwrap();
    }

    assert!(
        out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::ToolCallEnd { call_id: Some(cid), .. } if cid == "call_0"
        )),
        "first tool call must close cleanly"
    );

    out.clear();
    // Second tool call must stream immediately BEFORE `response.completed` arrives.
    for chunk in [
        json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "read_file"}
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "item_id": "fc_1",
            "delta": "{\"path\":\"b.rs\"}"
        }),
        json!({
            "type": "response.function_call_arguments.done",
            "output_index": 1,
            "item_id": "fc_1",
            "arguments": "{\"path\":\"b.rs\"}"
        }),
    ] {
        dec.decode_chunk(None, &chunk.to_string(), &mut out)
            .unwrap();
    }

    assert!(
        out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::ToolCallStart { call_id, .. } if call_id == "call_1"
        )),
        "second tool call must start immediately without waiting for response.completed"
    );
    assert!(
        out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::ToolCallArgsDelta { call_id: Some(cid), partial_json, .. }
                if cid == "call_1" && partial_json == "{\"path\":\"b.rs\"}"
        )),
        "second tool call delta must stream live"
    );
    assert!(
        out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::ToolCallEnd { call_id: Some(cid), .. } if cid == "call_1"
        )),
        "second tool call must close before response.completed"
    );
}

#[test]
fn resolve_codex_fast_alias_handles_multibyte_utf8_without_panicking() {
    // `'型'` spans bytes 7..10 in `"gpt-模型abc"` (len = 13 -> 13 - 5 = 8 mid-codepoint).
    assert_eq!(
        resolve_codex_fast_alias("openai/gpt-模型abc"),
        ("openai/gpt-模型abc".to_owned(), None)
    );
    assert_eq!(
        resolve_codex_fast_alias("openai/gpt-模型-FAST"),
        ("openai/gpt-模型".to_owned(), Some("priority".to_owned()))
    );
}

/// Issue #4128 + official Codex `AudioReference` (`codex-rs/protocol/src/models.rs`):
/// inline audio is `{type: input_audio, audio_url: data:<canonical>;base64,..}` and uploaded
/// audio is `{type: input_audio, file_id}`; the Chat-style `{input_audio: {data, format}}`
/// shape is not what Codex Responses accepts.
#[test]
fn flat_media_audio_renders_as_official_codex_input_audio() {
    let audio = |media_type: &str, source: MediaSource| FlatMedia {
        kind: MediaKind::Audio,
        media_type: CompactString::from(media_type),
        source,
        detail: None,
        filename: None,
        context: None,
        citations: None,
        video_metadata: None,
        media_resolution: None,
        media_options: None,
    };

    // 1) Inline base64 WAV -> canonical `audio_url` data URL; no Chat-style nested object.
    let wav = flat_media_to_responses_part(&audio(
        "audio/x-wav",
        MediaSource::Base64 {
            data: "UklGRg==".to_owned(),
        },
    ));
    assert_eq!(wav["type"], "input_audio");
    assert_eq!(wav["audio_url"], "data:audio/wav;base64,UklGRg==");
    assert!(wav.get("input_audio").is_none());

    // 2) The `data:` header MIME wins and is canonicalized (`audio/mp3` -> `audio/mpeg`).
    let mp3 = flat_media_to_responses_part(&audio(
        "application/octet-stream",
        MediaSource::Base64 {
            data: "data:audio/mp3;base64,SUQz".to_owned(),
        },
    ));
    assert_eq!(mp3["audio_url"], "data:audio/mpeg;base64,SUQz");
    for (mime, canonical) in [
        ("audio/m4a", "audio/mp4"),
        ("audio/webm", "audio/webm"),
        ("audio/ogg", "audio/ogg"),
    ] {
        let part = flat_media_to_responses_part(&audio(
            mime,
            MediaSource::Base64 {
                data: "AAAA".to_owned(),
            },
        ));
        assert_eq!(part["audio_url"], format!("data:{canonical};base64,AAAA"));
    }

    // 3) Formats outside the official five become the official text placeholder.
    let flac = flat_media_to_responses_part(&audio(
        "audio/flac",
        MediaSource::Base64 {
            data: "ZkxhQw==".to_owned(),
        },
    ));
    assert_eq!(flac["type"], "input_text");
    assert_eq!(flac["text"], CODEX_UNSUPPORTED_AUDIO_FORMAT_PLACEHOLDER);
    // ...and a malformed base64 payload never reaches upstream as `input_audio`.
    let broken = flat_media_to_responses_part(&audio(
        "audio/wav",
        MediaSource::Base64 {
            data: "not base64!".to_owned(),
        },
    ));
    assert_eq!(broken["text"], CODEX_AUDIO_PROCESSING_ERROR_PLACEHOLDER);

    // 4) Uploaded audio keeps `input_audio` with `file_id` (not the `input_file` fallback).
    let uploaded = flat_media_to_responses_part(&audio(
        "audio/wav",
        MediaSource::FileId {
            file_id: "file_abc".to_owned(),
        },
    ));
    assert_eq!(
        uploaded,
        json!({"type": "input_audio", "file_id": "file_abc"})
    );

    // 5) Remote audio URLs have no `input_audio` form; they keep the `input_file` shape.
    let remote = flat_media_to_responses_part(&audio(
        "audio/wav",
        MediaSource::Url {
            url: "https://e.test/a.wav".to_owned(),
        },
    ));
    assert_eq!(remote["type"], "input_file");
    assert_eq!(remote["file_url"], "https://e.test/a.wav");

    // 6) Video has no Responses `input_video`; inline video rides `input_file` with a name.
    let video = flat_media_to_responses_part(&FlatMedia {
        kind: MediaKind::Video,
        ..audio(
            "video/quicktime",
            MediaSource::Base64 {
                data: "AAAA".to_owned(),
            },
        )
    });
    assert_eq!(video["type"], "input_file");
    assert_eq!(video["filename"], "video.mov");
    assert_eq!(video["file_data"], "data:video/quicktime;base64,AAAA");

    // 5) Images and documents are untouched by this arm.
    let img = flat_media_to_responses_part(&FlatMedia {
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
    });
    assert_eq!(img["type"], "input_image");
    let doc = flat_media_to_responses_part(&FlatMedia {
        kind: MediaKind::Document,
        media_type: CompactString::const_new("application/pdf"),
        source: MediaSource::Base64 {
            data: "JVBERi0=".to_owned(),
        },
        detail: None,
        filename: None,
        context: None,
        citations: None,
        video_metadata: None,
        media_resolution: None,
        media_options: None,
    });
    assert_eq!(doc["type"], "input_file");
}

/// Production entry (wire parser -> `CodexOAuthBuilder::fill`) for every inbound audio form:
/// official Codex Responses `{audio_url}` / `{file_id}` in a user message and inside
/// `function_call_output`, legacy Chat-style `{input_audio: {data, format}}`, and OpenAI Chat
/// `input_audio` / `audio` alias / `file` audio attachments.
#[test]
fn codex_oauth_audio_round_trips_official_shapes_from_responses_and_chat_wire() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let builder = CodexOAuthBuilder::default();
    let ctx = SlotContext {
        slot_id: CompactString::const_new("slot-codex-1"),
        account_id: CompactString::const_new("acct-codex-1"),
        ..SlotContext::default()
    };
    let fill = |norm: NormalizedFlatRequest| {
        builder
            .fill(&AttemptDraft::from_shared(Arc::new(norm)), &ctx)
            .unwrap()
            .payload
            .input
    };

    let responses_raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "transcribe both"},
                {"type": "input_audio", "audio_url": "data:audio/x-wav;base64,UklGRg=="},
                {"type": "input_audio", "file_id": "file_audio_1"},
                {"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}}
            ]},
            {"type": "function_call", "call_id": "call_rec", "name": "record", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_rec", "output": [
                {"type": "input_text", "text": "clip"},
                {"type": "input_audio", "audio_url": "data:audio/ogg;base64,T2dnUw=="}
            ]}
        ]
    }))
    .unwrap();
    let norm = OpenAiResponsesWireParser
        .parse_normalized(&responses_raw, &HeaderMap::new())
        .unwrap();
    let input = fill(norm);
    let user = &input[0]["content"];
    assert_eq!(
        user[1],
        json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="})
    );
    assert_eq!(
        user[2],
        json!({"type": "input_audio", "file_id": "file_audio_1"})
    );
    assert_eq!(
        user[3],
        json!({"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"})
    );
    let tool_out = input
        .iter()
        .find(|v| v["type"] == "function_call_output")
        .expect("function_call_output present");
    assert_eq!(
        tool_out["output"],
        json!([
            {"type": "input_text", "text": "clip"},
            {"type": "input_audio", "audio_url": "data:audio/ogg;base64,T2dnUw=="}
        ])
    );
    assert!(
        !input.iter().skip(1).any(|v| v["type"] == "message"
            && v["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|p| p["type"] == "input_audio"))),
        "tool-output audio must stay inside function_call_output, not be promoted"
    );

    let chat_raw = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "listen"},
            {"type": "input_audio", "input_audio": {"data": "data:audio/webm;base64,GkXfow==", "format": "webm"}},
            {"type": "audio", "audio": {"data": "UklGRg==", "format": "wav"}},
            {"type": "file", "file": {"file_id": "file_voice", "filename": "note.m4a"}}
        ]}]
    }))
    .unwrap();
    let norm = OpenAiChatWireParser
        .parse_normalized(&chat_raw, &HeaderMap::new())
        .unwrap();
    let input = fill(norm);
    let user = &input[0]["content"];
    assert_eq!(user[1]["audio_url"], "data:audio/webm;base64,GkXfow==");
    assert_eq!(user[2]["audio_url"], "data:audio/wav;base64,UklGRg==");
    assert_eq!(
        user[3],
        json!({"type": "input_audio", "file_id": "file_voice"})
    );
}

#[test]
fn codex_oauth_preserves_parallel_tool_calls_false_for_responses_lite_without_tools() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gpt-5.4",
        true,
    ));
    req.items = vec![FlatItem::user_text(0, "ping")];
    req.params.parallel_tool_calls = Some(false);
    req.passthrough.extra_fields.insert(
        "inbound_headers".to_owned(),
        json!({"X-OpenAI-Internal-Codex-Responses-Lite": "true"}),
    );
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "vm-1");

    // Header supplied via `extra_fields["inbound_headers"]` preserves explicit `false`.
    let builder = CodexOAuthBuilder::new();
    let out = builder.fill(&draft, &ctx).unwrap();
    assert_eq!(out.payload.tools.len(), 0);
    assert_eq!(out.payload.parallel_tool_calls, Some(false));
    assert_eq!(
        out.headers
            .get("x-openai-internal-codex-responses-lite")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );

    // Header supplied via `envelope_config.inbound_headers` also preserves explicit `false`.
    let mut req_http = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gpt-5.4",
        true,
    ));
    req_http.items = vec![FlatItem::user_text(0, "ping")];
    req_http.params.parallel_tool_calls = Some(false);
    let mut env_cfg = CodexKernelEnvelopeConfig::default();
    env_cfg.inbound_headers.insert(
        http::header::HeaderName::from_static("x-openai-internal-codex-responses-lite"),
        http::header::HeaderValue::from_static("true"),
    );
    let out_http = CodexOAuthBuilder::new()
        .with_envelope_config(env_cfg)
        .fill(&AttemptDraft::from_shared(Arc::new(req_http)), &ctx)
        .unwrap();
    assert_eq!(out_http.payload.parallel_tool_calls, Some(false));

    // Without the lite header (or when `parallel_tool_calls: true`), empty tools still omits it.
    let mut req_plain = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gpt-5.4",
        true,
    ));
    req_plain.items = vec![FlatItem::user_text(0, "ping")];
    req_plain.params.parallel_tool_calls = Some(false);
    let out_plain = builder
        .fill(&AttemptDraft::from_shared(Arc::new(req_plain)), &ctx)
        .unwrap();
    assert_eq!(out_plain.payload.parallel_tool_calls, None);

    let mut req_lite_true = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "gpt-5.4",
        true,
    ));
    req_lite_true.items = vec![FlatItem::user_text(0, "ping")];
    req_lite_true.params.parallel_tool_calls = Some(true);
    req_lite_true.passthrough.extra_fields.insert(
        "inbound_headers".to_owned(),
        json!({"x-openai-internal-codex-responses-lite": "true"}),
    );
    let out_lite_true = builder
        .fill(&AttemptDraft::from_shared(Arc::new(req_lite_true)), &ctx)
        .unwrap();
    assert_eq!(out_lite_true.payload.parallel_tool_calls, None);
}

#[test]
fn responses_failed_usage_precedes_error_and_does_not_mark_output_started() {
    for kind in [
        "response.failed",
        "response.error",
        "response.completed",
        "response.incomplete",
        "response.done",
        "error",
    ] {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        let frame = json!({"type":kind,"response":{
            "status":"failed","error":{"code":"server_error","message":"synthetic error"},
            "usage":{"input_tokens":90,"input_tokens_details":{"cached_tokens":60},
                     "output_tokens":12,"output_tokens_details":{"reasoning_tokens":5}}
        }});
        decoder
            .decode_chunk(None, &frame.to_string(), &mut events)
            .unwrap();
        decoder.finish(&mut events).unwrap();
        let [FlatStreamEvent::Usage(usage), FlatStreamEvent::Error(_)] = events.as_slice() else {
            panic!("{kind} must retain reported usage before the terminal error");
        };
        assert_eq!(usage.input_tokens, Some(30));
        assert_eq!(usage.cache_read_input_tokens, Some(60));
        assert_eq!(usage.output_tokens, Some(12));
        assert_eq!(usage.reasoning_tokens, Some(5));
        assert!(!decoder.has_started_output());
    }
}

#[test]
fn codex_response_failed_classifies_input_codes_without_message_matching() {
    let decode = |code: Option<&str>| {
        let mut events = Vec::new();
        let error = match code {
            Some(code) => json!({"code":code,"message":"Rejected"}),
            None => json!({"message":"The file type you uploaded is not supported."}),
        };
        ResponsesUpstreamEventDecoder::for_codex("acct-test")
            .decode_chunk(
                None,
                &json!({"type":"response.failed","response":{"error":error}}).to_string(),
                &mut events,
            )
            .unwrap();
        let Some(FlatStreamEvent::Error(err)) = events.pop() else {
            panic!("missing error for {code:?}");
        };
        (err.status, err.retryable)
    };
    for (code, status, retryable) in [
        (Some("server_error"), 502, true),
        (Some("rate_limit_exceeded"), 429, true),
        (Some("turn_rate_limit_exceeded"), 429, true),
        (Some("model_rate_limit_exceeded"), 429, true),
        (Some("insufficient_quota"), 502, true),
        (Some("authentication_error"), 401, false),
    ] {
        assert_eq!(decode(code), (status, retryable), "{code:?}");
    }
    for code in [
        "invalid_prompt",
        "unsupported_file",
        "content_policy_violation",
        "invalid_access_program",
        "unsupported_access_program",
        "audio_too_large",
        "audio_too_short",
        "invalid_audio",
        "invalid_audio_data",
        "invalid_audio_format",
        "missing_audio_sample_rate",
    ] {
        assert_eq!(decode(Some(code)), (400, false), "{code}");
    }
    assert_eq!(decode(None), (502, true));
}

#[test]
fn responses_decoder_finish_fails_closed_on_truncated_stream_without_terminal_event() {
    // Clean EOF after partial output without `response.completed` / `incomplete` / `failed`
    // must return `Err(DecodeError::MalformedFrame(_))` without fabricating `Stop`.
    let mut trunc = ResponsesUpstreamEventDecoder::new();
    let mut events = Vec::new();
    trunc
        .decode_chunk(
            None,
            &json!({"type": "response.created", "response": {"id": "resp_cut", "model": "gpt-5.4"}})
                .to_string(),
            &mut events,
        )
        .unwrap();
    trunc
        .decode_chunk(
            None,
            &json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "msg_1", "delta": "partial"})
                .to_string(),
            &mut events,
        )
        .unwrap();
    let err = trunc.finish(&mut events).unwrap_err();
    assert!(matches!(err, DecodeError::MalformedFrame(_)));
    assert!(!trunc.has_emitted_stop());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, FlatStreamEvent::Stop { .. }))
    );

    // Empty stream with no activity returns `Ok(())`.
    let mut empty = ResponsesUpstreamEventDecoder::new();
    let mut empty_events = Vec::new();
    empty.finish(&mut empty_events).unwrap();

    // Stream terminated by `response.failed` returns `Ok(())` (error already emitted).
    let mut failed = ResponsesUpstreamEventDecoder::new();
    let mut failed_events = Vec::new();
    failed
        .decode_chunk(
            None,
            &json!({"type": "response.created", "response": {"id": "resp_err", "model": "gpt-5.4"}})
                .to_string(),
            &mut failed_events,
        )
        .unwrap();
    failed
        .decode_chunk(
            None,
            &json!({"type": "response.failed", "response": {"id": "resp_err", "status": "failed", "error": {"code": "server_error", "message": "upstream drop"}}})
                .to_string(),
            &mut failed_events,
        )
        .unwrap();
    failed.finish(&mut failed_events).unwrap();
    assert!(
        failed_events
            .iter()
            .any(|e| matches!(e, FlatStreamEvent::Error(_)))
    );
}

#[test]
fn codex_oauth_preserves_custom_tools_tool_choice_history_and_decodes_custom_tool_call() {
    use gateway_ir::FlatResultCollector;
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder, OpenAiResponsesWireParser,
    };

    let raw_req = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "tools": [
            { "type": "custom", "name": "exec" },
            {
                "type": "custom",
                "name": "apply_patch",
                "description": "Patch files",
                "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
            },
            {
                "type": "function",
                "name": "read_file",
                "description": "Read file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        ],
        "tool_choice": { "type": "custom", "name": "exec" },
        "input": [
            { "type": "message", "role": "user", "content": "Execute JS and read Cargo.toml" },
            {
                "type": "custom_tool_call",
                "id": "ctc_1",
                "call_id": "call_exec_1",
                "name": "exec",
                "input": "console.log(6 * 7)\n"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_exec_1",
                "output": "42\n"
            },
            {
                "type": "function_call",
                "id": "fc_2",
                "call_id": "call_read_2",
                "name": "read_file",
                "arguments": "{\"path\":\"Cargo.toml\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_read_2",
                "output": "[package]"
            }
        ]
    }))
    .unwrap();

    let norm = OpenAiResponsesWireParser
        .parse_normalized(&raw_req, &HeaderMap::new())
        .unwrap();
    let builder = CodexOAuthBuilder::default();
    let ctx = SlotContext {
        slot_id: CompactString::const_new("slot-codex-1"),
        account_id: CompactString::const_new("acct-codex-1"),
        ..SlotContext::default()
    };
    let draft = AttemptDraft::from_shared(Arc::new(norm.clone()));
    let outbound = builder.fill(&draft, &ctx).unwrap();

    // 1. Outbound tools preserve freeform `"type": "custom"` (without bogus `parameters` / `strict`).
    assert_eq!(
        outbound.payload.tools[0],
        json!({ "type": "custom", "name": "exec" })
    );
    assert_eq!(
        outbound.payload.tools[1],
        json!({
            "type": "custom",
            "name": "apply_patch",
            "description": "Patch files",
            "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
        })
    );
    assert_eq!(outbound.payload.tools[2]["type"], "function");

    // 2. Outbound `tool_choice` preserves `"type": "custom"` (and inside `allowed_tools`).
    assert_eq!(
        outbound.payload.tool_choice,
        Some(json!({ "type": "custom", "name": "exec" }))
    );
    let mut allowed_req = norm.clone();
    allowed_req.tool_choice = ToolChoice::Allowed {
        submode: CompactString::const_new("auto"),
        tools: vec!["exec".to_owned(), "read_file".to_owned()],
    };
    let allowed_out = builder
        .fill(&AttemptDraft::from_shared(Arc::new(allowed_req)), &ctx)
        .unwrap();
    assert_eq!(
        allowed_out.payload.tool_choice,
        Some(json!({
            "type": "allowed_tools",
            "mode": "auto",
            "tools": [
                { "type": "custom", "name": "exec" },
                { "type": "function", "name": "read_file" }
            ]
        }))
    );

    // 3. Outbound `input` history preserves `custom_tool_call` + `custom_tool_call_output`,
    // even on a later turn where `tools` is omitted.
    assert_eq!(
        outbound.payload.input[1],
        json!({
            "type": "custom_tool_call",
            "call_id": "call_exec_1",
            "name": "exec",
            "input": "console.log(6 * 7)\n"
        })
    );
    assert_eq!(
        outbound.payload.input[2],
        json!({
            "type": "custom_tool_call_output",
            "call_id": "call_exec_1",
            "output": "42\n"
        })
    );
    assert_eq!(outbound.payload.input[3]["type"], "function_call");
    assert_eq!(outbound.payload.input[4]["type"], "function_call_output");

    let mut toolless_followup = norm.clone();
    toolless_followup.tools.clear();
    toolless_followup.tool_choice = ToolChoice::Auto;
    let toolless_out = builder
        .fill(
            &AttemptDraft::from_shared(Arc::new(toolless_followup)),
            &ctx,
        )
        .unwrap();
    assert_eq!(toolless_out.payload.input[1]["type"], "custom_tool_call");
    assert_eq!(
        toolless_out.payload.input[2]["type"],
        "custom_tool_call_output"
    );

    // 4. End-to-end upstream Codex SSE `custom_tool_call` -> `ResponsesUpstreamEventDecoder`
    // -> `OpenAiResponsesStreamEncoder` & `OpenAiResponsesResponseRenderer`.
    let upstream_frames = [
        json!({
            "type": "response.created",
            "response": { "id": "resp_e2e_1", "model": "gpt-5.4" }
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "ctc_up_1",
                "type": "custom_tool_call",
                "status": "in_progress",
                "call_id": "call_up_1",
                "name": "exec",
                "input": ""
            }
        }),
        json!({
            "type": "response.custom_tool_call_input.delta",
            "output_index": 0,
            "item_id": "ctc_up_1",
            "delta": "const a = 21;\n"
        }),
        json!({
            "type": "response.custom_tool_call_input.delta",
            "output_index": 0,
            "item_id": "ctc_up_1",
            "delta": "console.log(a * 2);"
        }),
        json!({
            "type": "response.custom_tool_call_input.done",
            "output_index": 0,
            "item_id": "ctc_up_1",
            "input": "const a = 21;\nconsole.log(a * 2);"
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "ctc_up_1",
                "type": "custom_tool_call",
                "status": "completed",
                "call_id": "call_up_1",
                "name": "exec",
                "input": "const a = 21;\nconsole.log(a * 2);"
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_e2e_1",
                "model": "gpt-5.4",
                "status": "completed",
                "output": [{
                    "id": "ctc_up_1",
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_up_1",
                    "name": "exec",
                    "input": "const a = 21;\nconsole.log(a * 2);"
                }],
                "usage": { "input_tokens": 10, "output_tokens": 12, "total_tokens": 22 }
            }
        }),
    ];

    let mut dec = ResponsesUpstreamEventDecoder::new();
    let mut flat_events = Vec::new();
    for f in &upstream_frames {
        dec.decode_chunk(None, &f.to_string(), &mut flat_events)
            .unwrap();
    }
    dec.finish(&mut flat_events).unwrap();
    assert!(flat_events.iter().any(|e| matches!(
        e,
        FlatStreamEvent::ToolCallStart {
            call_id,
            name,
            is_custom: true,
            ..
        } if call_id == "call_up_1" && name == "exec"
    )));

    let mut enc = OpenAiResponsesStreamEncoder::new_websocket()
        .with_custom_tools(norm.effective_custom_tool_names());
    let mut col = FlatResultCollector::new();
    let mut client_frames: Vec<Value> = Vec::new();
    for ev in flat_events {
        col.push(ev.clone());
        for raw_line in enc.encode_ws_frames(ev).unwrap() {
            client_frames.push(serde_json::from_str(&raw_line).unwrap());
        }
    }
    assert!(
        !client_frames
            .iter()
            .any(|f| f["type"] == "response.function_call_arguments.delta"
                || f["type"] == "response.function_call_arguments.done")
    );
    let done_ev = client_frames
        .iter()
        .find(|f| f["type"] == "response.custom_tool_call_input.done")
        .unwrap();
    assert_eq!(done_ev["input"], "const a = 21;\nconsole.log(a * 2);");

    let rendered = OpenAiResponsesResponseRenderer
        .render_with_custom_tools(&col.finish().unwrap(), &norm.effective_custom_tool_names())
        .unwrap();
    let rendered_json: Value = serde_json::from_slice(&rendered.body).unwrap();
    assert_eq!(rendered_json["output"][0]["type"], "custom_tool_call");
    assert_eq!(
        rendered_json["output"][0]["input"],
        "const a = 21;\nconsole.log(a * 2);"
    );
}

#[test]
fn openai_responses_phase_namespace_text_and_single_reasoning_roundtrip() {
    use gateway_proto::wire::anthropic::AnthropicResponseRenderer;
    use gateway_proto::wire::gemini::GeminiResponseRenderer;
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder, OpenAiResponsesWireParser,
    };
    use gateway_proto::wire::{ClientResponseRenderer, InboundParser};
    use http::HeaderMap;
    use std::collections::BTreeSet;

    let raw_req = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "instructions": "Coordinate agents carefully.",
        "text": {
            "verbosity": "low",
            "format": {
                "type": "json_schema",
                "name": "risk_verdict",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": { "allow": { "type": "boolean" } },
                    "required": ["allow"],
                    "additionalProperties": false
                }
            }
        },
        "tools": [
            {
                "type": "namespace",
                "name": "collaboration",
                "description": "Sub-agent orchestration tools.",
                "tools": [
                    {
                        "type": "function",
                        "name": "spawn_agent",
                        "description": "Spawn a sub-agent",
                        "parameters": {
                            "type": "object",
                            "properties": { "message": { "type": "string" } },
                            "required": ["message"]
                        },
                        "strict": false
                    },
                    {
                        "type": "function",
                        "name": "list_agents",
                        "description": "List active agents",
                        "parameters": { "type": "object", "properties": {} }
                    }
                ]
            },
            {
                "type": "namespace",
                "name": "clock",
                "tools": [
                    {
                        "type": "function",
                        "name": "sleep",
                        "description": "Sleep N ms",
                        "parameters": {
                            "type": "object",
                            "properties": { "ms": { "type": "integer" } },
                            "required": ["ms"]
                        }
                    }
                ]
            },
            {
                "type": "function",
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string" } }
                }
            }
        ],
        "tool_choice": {
            "type": "function",
            "name": "spawn_agent",
            "namespace": "collaboration"
        },
        "input": [
            { "type": "message", "role": "user", "content": "Inspect the repo" },
            {
                "type": "message",
                "role": "assistant",
                "phase": "commentary",
                "content": [{ "type": "output_text", "text": "Spawning helper agent." }]
            },
            {
                "type": "function_call",
                "call_id": "call_ns_1",
                "name": "spawn_agent",
                "namespace": "collaboration",
                "arguments": "{\"message\":\"check tests\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_ns_1",
                "output": "{\"agent_id\":\"ag_1\"}"
            },
            {
                "type": "message",
                "role": "assistant",
                "phase": "commentary",
                "content": [{ "type": "output_text", "text": "Checking final status." }]
            },
            {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{ "type": "output_text", "text": "All checks passed." }]
            },
            { "type": "message", "role": "user", "content": "Continue" }
        ]
    }))
    .unwrap();

    let norm = OpenAiResponsesWireParser
        .parse_normalized(&raw_req, &HeaderMap::new())
        .unwrap();
    // Flat qualified tool names remain intact for cross-protocol upstreams (Anthropic/Chat/Gemini).
    assert_eq!(norm.tools[0].name, "collaboration__spawn_agent");
    assert_eq!(norm.tools[1].name, "collaboration__list_agents");
    assert_eq!(norm.tools[2].name, "clock__sleep");
    assert_eq!(norm.tools[3].name, "read_file");
    let ns_map = norm.effective_namespaced_tools();
    assert_eq!(
        ns_map.get("collaboration__spawn_agent"),
        Some(&(
            CompactString::const_new("collaboration"),
            "spawn_agent".to_owned()
        ))
    );
    assert_eq!(
        ns_map.get("clock__sleep"),
        Some(&(CompactString::const_new("clock"), "sleep".to_owned()))
    );

    let builder = CodexOAuthBuilder::default();
    let ctx = SlotContext {
        slot_id: CompactString::const_new("slot-codex-ns"),
        account_id: CompactString::const_new("acct-codex-ns"),
        ..SlotContext::default()
    };
    let outbound = builder
        .fill(&AttemptDraft::from_shared(Arc::new(norm.clone())), &ctx)
        .unwrap();

    // 1. Outbound `text` config preserves both `verbosity` and `format` (`json_schema`).
    let text_cfg = outbound
        .payload
        .text
        .as_ref()
        .expect("text config preserved");
    assert_eq!(text_cfg["verbosity"], "low");
    assert_eq!(text_cfg["format"]["type"], "json_schema");
    assert_eq!(text_cfg["format"]["name"], "risk_verdict");
    assert_eq!(text_cfg["format"]["strict"], true);

    // 2. Outbound `tools` preserves `type: "namespace"` grouping + `description` + unqualified inner names.
    assert_eq!(outbound.payload.tools.len(), 3);
    assert_eq!(outbound.payload.tools[0]["type"], "namespace");
    assert_eq!(outbound.payload.tools[0]["name"], "collaboration");
    assert_eq!(
        outbound.payload.tools[0]["description"],
        "Sub-agent orchestration tools."
    );
    assert_eq!(
        outbound.payload.tools[0]["tools"].as_array().unwrap().len(),
        2
    );
    assert_eq!(outbound.payload.tools[0]["tools"][0]["name"], "spawn_agent");
    assert_eq!(outbound.payload.tools[0]["tools"][1]["name"], "list_agents");
    assert_eq!(outbound.payload.tools[1]["type"], "namespace");
    assert_eq!(outbound.payload.tools[1]["name"], "clock");
    assert!(outbound.payload.tools[1].get("description").is_none());
    assert_eq!(outbound.payload.tools[1]["tools"][0]["name"], "sleep");
    assert_eq!(outbound.payload.tools[2]["type"], "function");
    assert_eq!(outbound.payload.tools[2]["name"], "read_file");

    // 3. Outbound `tool_choice` preserves `namespace` + unqualified `name` (direct and allowed_tools).
    assert_eq!(
        outbound.payload.tool_choice,
        Some(json!({
            "type": "function",
            "name": "spawn_agent",
            "namespace": "collaboration"
        }))
    );
    let mut allowed_req = norm.clone();
    allowed_req.tool_choice = ToolChoice::Allowed {
        submode: CompactString::const_new("auto"),
        tools: vec![
            "collaboration__spawn_agent".to_owned(),
            "read_file".to_owned(),
        ],
    };
    let allowed_out = builder
        .fill(&AttemptDraft::from_shared(Arc::new(allowed_req)), &ctx)
        .unwrap();
    assert_eq!(
        allowed_out.payload.tool_choice,
        Some(json!({
            "type": "allowed_tools",
            "mode": "auto",
            "tools": [
                { "type": "function", "name": "spawn_agent", "namespace": "collaboration" },
                { "type": "function", "name": "read_file" }
            ]
        }))
    );

    // 4. Outbound `input` preserves `message.phase`, keeps distinct phases separate, and
    // preserves `function_call.namespace` even when `tools` is omitted on follow-up turns.
    assert_eq!(outbound.payload.input[1]["type"], "message");
    assert_eq!(outbound.payload.input[1]["phase"], "commentary");
    assert_eq!(outbound.payload.input[2]["type"], "function_call");
    assert_eq!(outbound.payload.input[2]["name"], "spawn_agent");
    assert_eq!(outbound.payload.input[2]["namespace"], "collaboration");
    assert_eq!(outbound.payload.input[4]["type"], "message");
    assert_eq!(outbound.payload.input[4]["phase"], "commentary");
    assert_eq!(outbound.payload.input[5]["type"], "message");
    assert_eq!(outbound.payload.input[5]["phase"], "final_answer");

    let mut toolless_req = norm.clone();
    toolless_req.tools.clear();
    toolless_req.tool_choice = ToolChoice::Auto;
    let toolless_out = builder
        .fill(&AttemptDraft::from_shared(Arc::new(toolless_req)), &ctx)
        .unwrap();
    assert_eq!(toolless_out.payload.input[2]["name"], "spawn_agent");
    assert_eq!(toolless_out.payload.input[2]["namespace"], "collaboration");

    // 5. Upstream Responses SSE -> decoder -> downstream SSE/WS/JSON + cross-protocol renderers.
    let real_rs_id = "rs_0a1b2c3d4e5f67890123456789abcdef0123456789abcdef01";
    let upstream_frames = [
        json!({
            "type": "response.created",
            "response": { "id": "resp_fidelity_1", "model": "gpt-5.4" }
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": { "id": real_rs_id, "type": "reasoning", "summary": [] }
        }),
        json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "item_id": real_rs_id,
            "summary_index": 0,
            "delta": "Step 1. "
        }),
        json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "item_id": real_rs_id,
            "summary_index": 0,
            "delta": "Step 2."
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": real_rs_id,
                "type": "reasoning",
                "summary": [{ "type": "summary_text", "text": "Step 1. Step 2." }],
                "encrypted_content": "gAAAAABenc_real_blob"
            }
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {
                "id": "msg_up_1",
                "type": "message",
                "role": "assistant",
                "phase": "commentary",
                "status": "in_progress",
                "content": []
            }
        }),
        json!({
            "type": "response.output_text.delta",
            "output_index": 1,
            "item_id": "msg_up_1",
            "content_index": 0,
            "delta": "Calling sub-agent."
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "id": "msg_up_1",
                "type": "message",
                "role": "assistant",
                "phase": "commentary",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "Calling sub-agent." }]
            }
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 2,
            "item": {
                "id": "fc_up_1",
                "type": "function_call",
                "call_id": "call_spawn_1",
                "name": "spawn_agent",
                "namespace": "collaboration",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 2,
            "item_id": "fc_up_1",
            "delta": "{\"message\":\"run\"}"
        }),
        // Intentionally omit `namespace` on `.done` to verify it does not clobber qualified slot name.
        json!({
            "type": "response.function_call_arguments.done",
            "output_index": 2,
            "item_id": "fc_up_1",
            "name": "spawn_agent",
            "arguments": "{\"message\":\"run\"}"
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 2,
            "item": {
                "id": "fc_up_1",
                "type": "function_call",
                "call_id": "call_spawn_1",
                "name": "spawn_agent",
                "namespace": "collaboration",
                "arguments": "{\"message\":\"run\"}",
                "status": "completed"
            }
        }),
        // Phase delivered only on `output_item.done` (not `output_item.added`).
        json!({
            "type": "response.output_item.added",
            "output_index": 3,
            "item": {
                "id": "msg_up_2",
                "type": "message",
                "role": "assistant",
                "status": "in_progress",
                "content": []
            }
        }),
        json!({
            "type": "response.output_text.delta",
            "output_index": 3,
            "item_id": "msg_up_2",
            "content_index": 0,
            "delta": "Done."
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 3,
            "item": {
                "id": "msg_up_2",
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "Done." }]
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_fidelity_1",
                "model": "gpt-5.4",
                "status": "completed",
                "output": [],
                "usage": { "input_tokens": 20, "output_tokens": 15, "total_tokens": 35 }
            }
        }),
    ];

    let mut dec = ResponsesUpstreamEventDecoder::new();
    let mut flat_events = Vec::new();
    for f in &upstream_frames {
        dec.decode_chunk(None, &f.to_string(), &mut flat_events)
            .unwrap();
    }
    dec.finish(&mut flat_events).unwrap();

    let mut ws_enc =
        OpenAiResponsesStreamEncoder::new_websocket().with_namespaced_tools(ns_map.clone());
    let mut col = FlatResultCollector::new();
    let mut frames: Vec<Value> = Vec::new();
    for ev in flat_events {
        col.push(ev.clone());
        for line in ws_enc.encode_ws_frames(ev).unwrap() {
            frames.push(serde_json::from_str(&line).unwrap());
        }
    }

    // Single merged reasoning item with real upstream `rs_*` ID on added + done + completed!
    let reasoning_added: Vec<&Value> = frames
        .iter()
        .filter(|f| f["type"] == "response.output_item.added" && f["item"]["type"] == "reasoning")
        .collect();
    assert_eq!(reasoning_added.len(), 1);
    assert_eq!(reasoning_added[0]["item"]["id"], real_rs_id);

    let reasoning_done: Vec<&Value> = frames
        .iter()
        .filter(|f| f["type"] == "response.output_item.done" && f["item"]["type"] == "reasoning")
        .collect();
    assert_eq!(reasoning_done.len(), 1);
    assert_eq!(reasoning_done[0]["item"]["id"], real_rs_id);
    assert_eq!(
        reasoning_done[0]["item"]["encrypted_content"],
        "gAAAAABenc_real_blob"
    );
    assert_eq!(
        reasoning_done[0]["item"]["summary"][0]["text"],
        "Step 1. Step 2."
    );

    let completed = frames
        .iter()
        .find(|f| f["type"] == "response.completed")
        .unwrap();
    let out_items = completed["response"]["output"].as_array().unwrap();
    assert_eq!(out_items.len(), 4);
    assert_eq!(out_items[0]["type"], "reasoning");
    assert_eq!(out_items[0]["id"], real_rs_id);
    assert_eq!(out_items[0]["encrypted_content"], "gAAAAABenc_real_blob");
    assert_eq!(out_items[1]["type"], "message");
    assert_eq!(out_items[1]["phase"], "commentary");
    assert_eq!(out_items[2]["type"], "function_call");
    assert_eq!(out_items[2]["name"], "spawn_agent");
    assert_eq!(out_items[2]["namespace"], "collaboration");
    assert_eq!(out_items[3]["type"], "message");
    assert_eq!(out_items[3]["phase"], "final_answer");

    // Commentary phase also present on `output_item.added`.
    let msg_added: Vec<&Value> = frames
        .iter()
        .filter(|f| f["type"] == "response.output_item.added" && f["item"]["type"] == "message")
        .collect();
    assert_eq!(msg_added[0]["item"]["phase"], "commentary");

    // Function call namespace also present on `output_item.added`.
    let fc_added = frames
        .iter()
        .find(|f| f["type"] == "response.output_item.added" && f["item"]["type"] == "function_call")
        .unwrap();
    assert_eq!(fc_added["item"]["name"], "spawn_agent");
    assert_eq!(fc_added["item"]["namespace"], "collaboration");

    // Non-streaming Responses renderer preserves all 4 items identically.
    let collected = col.finish().unwrap();
    let rendered = OpenAiResponsesResponseRenderer
        .render_with_responses_context(&collected, &BTreeSet::new(), &ns_map)
        .unwrap();
    let body: Value = serde_json::from_slice(&rendered.body).unwrap();
    let r_out = body["output"].as_array().unwrap();
    assert_eq!(r_out.len(), 4);
    assert_eq!(r_out[0]["type"], "reasoning");
    assert_eq!(r_out[0]["id"], real_rs_id);
    assert_eq!(r_out[0]["encrypted_content"], "gAAAAABenc_real_blob");
    assert_eq!(r_out[0]["summary"][0]["text"], "Step 1. Step 2.");
    assert_eq!(r_out[1]["type"], "message");
    assert_eq!(r_out[1]["phase"], "commentary");
    assert_eq!(r_out[2]["type"], "function_call");
    assert_eq!(r_out[2]["name"], "spawn_agent");
    assert_eq!(r_out[2]["namespace"], "collaboration");
    assert_eq!(r_out[3]["type"], "message");
    assert_eq!(r_out[3]["phase"], "final_answer");

    // Cross-protocol Anthropic & Gemini non-streaming renderers still keep visible thinking
    // summary text when `FlatBlock::Thinking` merges `text` + `ResponsesEncryptedContent`.
    let anth_rendered = AnthropicResponseRenderer.render(&collected).unwrap();
    let anth_body: Value = serde_json::from_slice(&anth_rendered.body).unwrap();
    assert_eq!(anth_body["content"][0]["type"], "thinking");
    assert_eq!(anth_body["content"][0]["thinking"], "Step 1. Step 2.");

    let gem_rendered = GeminiResponseRenderer.render(&collected).unwrap();
    let gem_body: Value = serde_json::from_slice(&gem_rendered.body).unwrap();
    assert_eq!(
        gem_body["candidates"][0]["content"]["parts"][0]["thought"],
        true
    );
    assert_eq!(
        gem_body["candidates"][0]["content"]["parts"][0]["text"],
        "Step 1. Step 2."
    );

    // Cross-protocol upstream (e.g. Claude/Gemini returning flat `collaboration__spawn_agent`
    // without `namespace`) still restores `name` + `namespace` on Responses downstream!
    let mut cross_enc = OpenAiResponsesStreamEncoder::new_websocket().with_namespaced_tools(ns_map);
    let mut cross_frames: Vec<Value> = Vec::new();
    for ev in [
        FlatStreamEvent::MessageStart {
            message_id: "resp_cross_ns".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::ToolCallStart {
            index: 0,
            call_id: "call_cross_ns".to_owned(),
            name: "collaboration__spawn_agent".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: None,
            partial_json: "{\"message\":\"hi\"}".to_owned(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 0,
            call_id: None,
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ] {
        for line in cross_enc.encode_ws_frames(ev).unwrap() {
            cross_frames.push(serde_json::from_str(&line).unwrap());
        }
    }
    let cross_completed = cross_frames
        .iter()
        .find(|f| f["type"] == "response.completed")
        .unwrap();
    assert_eq!(
        cross_completed["response"]["output"][0]["name"],
        "spawn_agent"
    );
    assert_eq!(
        cross_completed["response"]["output"][0]["namespace"],
        "collaboration"
    );
}

#[test]
fn unsatisfiable_schema_mark_and_lookup_use_matching_normalized_per_tool_hash() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "gpt-5.4".to_owned();
    req.facts.inbound_proto = gateway_ir::WireProtocol::OpenAiResponses;
    req.items.push(FlatItem::user_text(0, "call tools"));
    let mut bad_tool = FlatToolDef::function(
        "bad_tool",
        Some("broken schema".to_owned()),
        json!({
            "allOf": [{
                "type": "object",
                "properties": { "q": { "type": "string" } },
                "required": ["q"]
            }]
        }),
    );
    bad_tool.strict = Some(true);
    let mut good_tool = FlatToolDef::function(
        "good_tool",
        Some("valid schema".to_owned()),
        json!({
            "type": "object",
            "properties": { "id": { "type": "string" } },
            "required": ["id"]
        }),
    );
    good_tool.strict = Some(true);
    req.tools.push(bad_tool);
    req.tools.push(good_tool);

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let cache = Arc::new(UnfitFeatureCache::default());
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-slot-9");

    // Targeted error mentioning `bad_tool` must downgrade ONLY `bad_tool` to `strict: false`.
    let marked = mark_unsatisfiable_tools_for_draft(
        &cache,
        "codex-slot-9",
        &draft,
        "Invalid schema for function 'bad_tool': Unsatisfiable schema",
    );
    assert_eq!(marked, 1);

    let builder = CodexOAuthBuilder::new().with_unfit_cache(Arc::clone(&cache));
    let outbound = builder.fill(&draft, &ctx).unwrap();
    assert_eq!(outbound.payload.tools.len(), 2);
    // P0-10: normalized parameters (no root `allOf`) must be emitted!
    assert!(
        outbound.payload.tools[0]["parameters"]
            .get("allOf")
            .is_none()
    );
    assert_eq!(outbound.payload.tools[0]["parameters"]["type"], "object");
    assert_eq!(
        outbound.payload.tools[0]["parameters"]["properties"]["q"]["type"],
        "string"
    );
    // P0-9: `bad_tool` downgraded to `strict: false`, `good_tool` remains `strict: true`.
    assert_eq!(outbound.payload.tools[0]["strict"], json!(false));
    assert_eq!(outbound.payload.tools[1]["strict"], json!(true));

    // Generic error without tool name marks all strict tools.
    let marked_all = mark_unsatisfiable_tools_for_draft(
        &cache,
        "codex-slot-9",
        &draft,
        "Unsatisfiable schema in request",
    );
    assert!(marked_all >= 2);
    let outbound_all = builder.fill(&draft, &ctx).unwrap();
    assert_eq!(outbound_all.payload.tools[1]["strict"], json!(false));
}

#[test]
fn purified_session_clears_replay_from_options_and_extra() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "gpt-5.4".to_owned();
    req.items.push(FlatItem::user_text(0, "hello"));
    req.passthrough.previous_response_id = Some("resp_old".into());
    req.passthrough
        .extra_fields
        .insert("ws_replay".into(), json!({"turn":1}));
    let draft = AttemptDraft::from_shared(Arc::new(req));
    for replay in [None, Some(json!({"turn":2}))] {
        let builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
            options: CodexKernelOptions {
                ws_replay: replay.clone(),
                ..Default::default()
            },
            ..Default::default()
        });
        let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "slot");
        for purified in [false, true] {
            ctx.session_purified = purified;
            let payload = builder.fill(&draft, &ctx).unwrap().payload;
            let env = builder.build_kernel_envelope(&draft, &ctx, payload);
            assert_eq!(env.session.previous_response_id.is_none(), purified);
            let actual = env.options.and_then(|opts| opts.ws_replay);
            assert_eq!(
                actual,
                (!purified).then(|| replay.clone().unwrap_or(json!({"turn":1})))
            );
        }
    }
}

#[test]
fn codex_kernel_options_runtime_policy_fields_and_empty_omission() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "gpt-5.4".to_owned();
    req.items.push(FlatItem::user_text(0, "hello"));
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-opt");

    // Empty options must serialize as `None` (omitted from envelope JSON).
    let empty_builder = CodexOAuthBuilder::new();
    let empty_payload = empty_builder.fill(&draft, &ctx).unwrap().payload;
    let empty_env = empty_builder.build_kernel_envelope(&draft, &ctx, empty_payload);
    assert!(empty_env.options.is_none());
    let empty_json = serde_json::to_value(&empty_env).unwrap();
    assert!(empty_json.get("options").is_none());

    // Populated runtime policy options serialize accurately.
    let policy_builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
        options: CodexKernelOptions {
            upstream_transport: Some("http".to_owned()),
            user_agent: Some("codex_cli_rs/0.180.0".to_owned()),
            client_features: Some(true),
            analytics: Some(false),
            ws_replay: Some(json!({"turn": 1})),
            ..Default::default()
        },
        ..Default::default()
    });
    let payload = policy_builder.fill(&draft, &ctx).unwrap().payload;
    let env = policy_builder.build_kernel_envelope(&draft, &ctx, payload);
    let env_json = serde_json::to_value(&env).unwrap();
    assert_eq!(env_json["options"]["upstream_transport"], "http");
    assert_eq!(env_json["options"]["user_agent"], "codex_cli_rs/0.180.0");
    assert_eq!(env_json["options"]["client_features"], true);
    assert_eq!(env_json["options"]["analytics"], false);
    assert_eq!(env_json["options"]["ws_replay"], json!({"turn": 1}));
}

#[test]
fn codex_responses_enum_format_uses_prompt_directive_and_omits_invalid_text_format() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "gpt-5.4".to_owned();
    req.params.response_format = Some(json!({ "type": "enum", "values": ["YES", "NO"] }));
    req.items.push(FlatItem::user_text(0, "Choose one"));
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-enum");

    let outbound = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap();
    assert!(
        outbound.payload.text.is_none(),
        "must not emit invalid text.format type=enum"
    );
    let inst = outbound.payload.instructions.as_deref().unwrap_or("");
    assert!(
        inst.contains("YES\nNO"),
        "instructions must carry enum directive: {inst}"
    );
}

#[test]
fn responses_instructions_kept_preserves_leading_developer_without_folding() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let body = json!({
        "model": "gpt-5.4",
        "instructions": "Stable top-level prompt.",
        "input": [
            { "type": "message", "role": "developer", "content": "Dynamic workspace context." },
            { "type": "message", "role": "user", "content": "hello" }
        ]
    });
    let req = OpenAiResponsesWireParser
        .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    assert!(should_keep_responses_instructions(&draft));

    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-inst");
    let outbound = CodexOAuthBuilder::new()
        .with_instructions_kept(should_keep_responses_instructions(&draft))
        .fill(&draft, &ctx)
        .unwrap();
    assert_eq!(
        outbound.payload.instructions.as_deref(),
        Some("Stable top-level prompt.")
    );
    assert_eq!(outbound.payload.input[0]["role"], "developer");
    assert_eq!(
        outbound.payload.input[0]["content"][0]["text"],
        "Dynamic workspace context."
    );
    assert_eq!(outbound.payload.input[1]["role"], "user");

    // When only top-level `instructions` is present (no leading developer), keep it in `instructions`.
    let solo_body = json!({
        "model": "gpt-5.4",
        "instructions": "Only top-level.",
        "input": [{ "type": "message", "role": "user", "content": "hi" }]
    });
    let solo_req = OpenAiResponsesWireParser
        .parse(&serde_json::to_vec(&solo_body).unwrap(), &HeaderMap::new())
        .unwrap();
    let solo_draft = AttemptDraft::from_shared(Arc::new(solo_req));
    assert!(!should_keep_responses_instructions(&solo_draft));
    let solo_out = CodexOAuthBuilder::new()
        .with_instructions_kept(should_keep_responses_instructions(&solo_draft))
        .fill(&solo_draft, &ctx)
        .unwrap();
    assert_eq!(
        solo_out.payload.instructions.as_deref(),
        Some("Only top-level.")
    );
    assert_eq!(solo_out.payload.input[0]["role"], "user");

    // Consecutive leading `developer` messages without top-level `instructions` must remain
    // separate items in wire order (matching Codex CLI 0.178.0 input shape).
    let multi_dev_body = json!({
        "model": "gpt-5.4",
        "input": [
            { "type": "message", "role": "developer", "content": "A" },
            { "type": "message", "role": "developer", "content": "B" },
            { "type": "message", "role": "user", "content": "C" }
        ]
    });
    let multi_dev_req = OpenAiResponsesWireParser
        .parse(
            &serde_json::to_vec(&multi_dev_body).unwrap(),
            &HeaderMap::new(),
        )
        .unwrap();
    let multi_dev_draft = AttemptDraft::from_shared(Arc::new(multi_dev_req));
    assert!(should_keep_responses_instructions(&multi_dev_draft));
    let multi_dev_out = CodexOAuthBuilder::new()
        .with_instructions_kept(should_keep_responses_instructions(&multi_dev_draft))
        .fill(&multi_dev_draft, &ctx)
        .unwrap();
    assert!(multi_dev_out.payload.instructions.is_none());
    assert_eq!(multi_dev_out.payload.input.len(), 3);
    assert_eq!(multi_dev_out.payload.input[0]["role"], "developer");
    assert_eq!(multi_dev_out.payload.input[0]["content"][0]["text"], "A");
    assert_eq!(multi_dev_out.payload.input[1]["role"], "developer");
    assert_eq!(multi_dev_out.payload.input[1]["content"][0]["text"], "B");
    assert_eq!(multi_dev_out.payload.input[2]["role"], "user");
    assert_eq!(multi_dev_out.payload.input[2]["content"][0]["text"], "C");
}

#[test]
fn codex_native_compat_telemetry_headers_and_image_generation_call_stream() {
    let mut req =
        NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::OpenAiChat, "gpt-5.4", true));
    req.items.push(FlatItem::user_text(0, "draw a cat"));
    req.passthrough
        .extra_fields
        .insert("service_tier".to_owned(), json!("auto"));
    req.after_parse();

    let mut inbound_headers = http::HeaderMap::new();
    inbound_headers.insert(
        "x-codex-installation-id",
        "caller-spoofed-id".parse().unwrap(),
    );
    inbound_headers.insert("chatgpt-account-id", "caller-spoofed-acct".parse().unwrap());
    inbound_headers.insert("openai-beta", "caller-spoofed-beta".parse().unwrap());
    inbound_headers.insert("authorization", "Bearer caller-secret".parse().unwrap());
    inbound_headers.insert("x-codex-beta-features", "keep-me".parse().unwrap());
    inbound_headers.insert(
        "x-codex-turn-metadata",
        r#"{"turn_id":"t1","installation_id":"caller-spoofed-id"}"#
            .parse()
            .unwrap(),
    );

    let install_id = ensure_uuid_v4_installation_id(None, "slot-telemetry-1");
    assert!(looks_like_uuid(&install_id));

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let slot_ctx = SlotContext::new(TargetChannel::CodexOAuth, "slot-telemetry-1");
    let builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
        inbound_headers: inbound_headers.clone(),
        session_id: Some("sess-telemetry-1".to_owned()),
        request_id: Some("req-telemetry-1".to_owned()),
        options: CodexKernelOptions {
            installation_id: Some(install_id.clone()),
            client_environment: Some(default_codex_client_environment()),
            telemetry_runtime: Some(default_codex_telemetry_runtime()),
            user_agent: Some(DEFAULT_CODEX_USER_AGENT.to_owned()),
            upstream_transport: Some("websocket".to_owned()),
            client_features: Some(true),
            analytics: Some(true),
            ws_replay: Some(json!({"previous_response_id": "resp_prev_1"})),
        },
        ..CodexKernelEnvelopeConfig::default()
    });
    let out = builder.fill(&draft, &slot_ctx).unwrap();
    // Translated Chat -> Codex omits service_tier="auto".
    assert!(out.payload.service_tier.is_none());
    let env: CodexKernelEnvelope =
        serde_json::from_value(out.transport_envelope.expect("codex envelope")).unwrap();
    assert_eq!(env.request_id.as_deref(), Some("req-telemetry-1"));
    assert_eq!(
        env.options
            .as_ref()
            .and_then(|o| o.installation_id.as_deref()),
        Some(install_id.as_str())
    );
    assert_eq!(
        env.options
            .as_ref()
            .and_then(|o| o.client_environment.as_ref())
            .and_then(|v| v.get("machine"))
            .and_then(Value::as_str),
        Some("x86_64")
    );
    // Managed downstream headers stripped, x-codex-turn-metadata installation_id rewritten.
    assert!(!env.headers.contains_key("x-codex-installation-id"));
    assert!(!env.headers.contains_key("chatgpt-account-id"));
    assert!(!env.headers.contains_key("cookie"));
    assert!(!env.headers.contains_key("authorization"));
    assert_eq!(
        env.headers.get("x-codex-beta-features").map(String::as_str),
        Some("keep-me")
    );
    assert!(
        env.headers
            .get("x-codex-turn-metadata")
            .is_some_and(|v| v.contains(&install_id) && !v.contains("caller-spoofed-id"))
    );

    let ws_hdrs = assemble_codex_outbound_headers(&env, Some("tok-1"), Some("acct-1"), true);
    assert!(
        ws_hdrs
            .iter()
            .any(|(k, v)| k == "openai-beta" && v == WEBSOCKET_BETA)
    );
    assert!(
        ws_hdrs
            .iter()
            .any(|(k, v)| k == "user-agent" && v == DEFAULT_CODEX_USER_AGENT)
    );
    assert!(
        ws_hdrs
            .iter()
            .any(|(k, v)| k == "x-codex-installation-id" && v == &install_id)
    );
    assert!(!ws_hdrs.iter().any(|(_, v)| v == "caller-spoofed-id"));

    // Compatibility normalizer strips unreferenced item_ id and reasoning.status/content.
    let mut items = vec![
        json!({"type": "message", "id": "item_unreferenced", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}),
        json!({"type": "reasoning", "status": "completed", "encrypted_content": "enc", "content": [{"type": "reasoning_text", "text": "redundant"}]}),
    ];
    normalize_codex_input_items_compat(&mut items);
    assert!(items[0].get("id").is_none());
    assert!(items[1].get("status").is_none());
    assert!(items[1].get("content").is_none());

    // Decoder handles image_generation_call events and image input/output tokens.
    let mut dec = ResponsesUpstreamEventDecoder::default();
    let mut events = Vec::new();
    dec.decode_chunk(
        Some("response.image_generation_call.partial_image"),
        r#"{"type":"response.image_generation_call.partial_image","item_id":"ig_1","partial_image_b64":"AAAA","output_format":"png"}"#,
        &mut events,
    ).unwrap();
    dec.decode_chunk(
        Some("response.image_generation_call.completed"),
        r#"{"type":"response.image_generation_call.completed","item_id":"ig_1","result":"iVBORw0KGgo=","output_format":"png"}"#,
        &mut events,
    )
    .unwrap();
    dec.decode_chunk(
        Some("response.completed"),
        r#"{"type":"response.completed","response":{"id":"resp_img_1","model":"gpt-5.4","tool_usage":{"image_gen":{"input_tokens":80,"output_tokens":140,"cached_tokens":20,"cached_tokens_details":{"cached_text_tokens":5,"cached_image_tokens":15}}},"usage":{"input_tokens":100,"output_tokens":60,"input_tokens_details":{"image_tokens":40},"output_tokens_details":{"image_tokens":55}}}}"#,
        &mut events,
    )
    .unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, FlatStreamEvent::MediaOutput { .. }))
    );
    let usage_ev = events
        .iter()
        .find_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(u),
            _ => None,
        })
        .expect("usage event");
    assert_eq!(usage_ev.image_input_tokens, Some(40));
    assert_eq!(
        usage_ev
            .image_tool
            .unwrap()
            .cached_tokens_details
            .unwrap()
            .cached_image_tokens,
        15
    );
    assert_eq!(usage_ev.image_output_tokens, Some(55));
}

#[test]
fn responses_lite_astra_native_passthrough_preserves_wire_layout_and_header_consistency() {
    use gateway_proto::wire::InboundParser as _;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    assert_eq!(DEFAULT_CODEX_VERSION, "0.180.0");
    assert!(DEFAULT_CODEX_USER_AGENT.contains("0.180.0"));

    let down_uuid = "11111111-2222-4333-8444-555555555555";
    let slot_uuid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let raw_body = json!({
        "model": "gpt-6.3-astra",
        "input": [
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-1"}]},
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-2"}]},
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-3"}]},
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-4"}]},
            {
                "type": "additional_tools",
                "tools": [
                    {"type": "function", "name": "exec_command", "parameters": {"type": "object"}},
                    {"type": "web_search_preview_2025_03_11"}
                ]
            },
            {"type": "configuration_update", "reasoning": {"effort": "high", "summary": "auto"}},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "user-1"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "user-2"}]}
        ],
        "tools": [],
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "store": false,
        "stream": true,
        "prompt_cache_key": "sess-astra-1",
        "client_metadata": {
            "x-codex-installation-id": down_uuid,
            "installationId": down_uuid,
            "x-codex-turn-metadata": format!(r#"{{"installation_id":"{down_uuid}","cwd":"/工作区/项目"}}"#),
            "x-openai-subagent": "review",
            "chatgpt-account-id": "caller-acct-leak"
        }
    });

    let mut inbound_headers = HeaderMap::new();
    inbound_headers.insert(
        "x-openai-internal-codex-responses-lite",
        "true".parse().unwrap(),
    );
    inbound_headers.insert("x-codex-exclude", "".parse().unwrap());
    inbound_headers.insert("x-codex-turn-id", "turn-99".parse().unwrap());
    inbound_headers.insert(
        "x-responsesapi-include-timing-metrics",
        "true".parse().unwrap(),
    );
    inbound_headers.insert("traceparent", "00-abc-def-01".parse().unwrap());
    inbound_headers.insert(
        "x-codex-turn-metadata",
        r#"{"turn_id":"turn-99","installation_id":"11111111-2222-4333-8444-555555555555","cwd":"/工作区"}"#
            .parse()
            .unwrap(),
    );

    let raw_bytes = serde_json::to_vec(&raw_body).unwrap();
    let req = OpenAiResponsesWireParser
        .parse_normalized(&raw_bytes, &inbound_headers)
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-slot-astra");

    let builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
        inbound_headers: inbound_headers.clone(),
        session_id: Some("sess-astra-1".to_owned()),
        request_id: Some("req-astra-1".to_owned()),
        options: CodexKernelOptions {
            installation_id: Some(slot_uuid.to_owned()),
            client_features: Some(true),
            ..CodexKernelOptions::default()
        },
        raw_inbound_body: Some(raw_body.clone()),
        ..CodexKernelEnvelopeConfig::default()
    });

    let out = builder.fill(&draft, &ctx).unwrap();
    assert!(out.payload.is_raw_passthrough());
    assert!(out.payload.has_any_tools());
    assert_eq!(
        out.payload
            .effective_reasoning()
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_str),
        Some("high")
    );

    let env_json = out.transport_envelope.expect("codex envelope");
    let payload = builder.fill_payload(&draft, &ctx).unwrap();
    let typed = builder.build_kernel_envelope(&draft, &ctx, payload);
    assert_eq!(serde_json::to_value(&typed).unwrap(), env_json);
    assert_eq!(
        serde_json::to_vec(&typed.body).unwrap(),
        serde_json::to_vec(&out.payload).unwrap()
    );
    // Compare the former two-pass dispatch with the typed path after slot isolation.
    let mut legacy = out.payload;
    let mut direct = builder.fill_payload(&draft, &ctx).unwrap();
    for payload in [&mut legacy, &mut direct] {
        payload.set_prompt_cache_key(Some("isolated-session".to_owned()), true);
    }
    let wire = |payload| {
        serde_json::to_vec(&builder.build_kernel_envelope(&draft, &ctx, payload)).unwrap()
    };
    assert_eq!(wire(direct), wire(legacy));
    let body = &env_json["body"];
    // Native passthrough preserves 4 separate developer messages, additional_tools,
    // configuration_update, 2 unmerged user messages, top-level tools: [], and tool_choice: "auto".
    assert!(body.get("instructions").is_none());
    assert_eq!(body["tools"], json!([]));
    assert_eq!(body["tool_choice"], json!("auto"));
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 8);
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[3]["role"], "developer");
    assert_eq!(input[4]["type"], "additional_tools");
    assert_eq!(input[4]["tools"][1]["type"], "web_search");
    assert_eq!(input[5]["type"], "configuration_update");
    assert_eq!(input[6]["role"], "user");
    assert_eq!(input[7]["role"], "user");

    // client_metadata preserved, cross-account key scrubbed, installation IDs rewritten.
    let cm = body["client_metadata"].as_object().unwrap();
    assert!(!cm.contains_key("chatgpt-account-id"));
    assert_eq!(cm["x-codex-installation-id"], slot_uuid);
    assert_eq!(cm["installationId"], slot_uuid);
    assert_eq!(cm["x-openai-subagent"], "review");
    let nested_tm = cm["x-codex-turn-metadata"].as_str().unwrap();
    assert!(
        nested_tm.is_ascii(),
        "nested turn_metadata must be ASCII JSON"
    );
    assert!(nested_tm.contains(slot_uuid));
    assert!(!nested_tm.contains(down_uuid));

    // Headers: Responses Lite preserved, empty x-codex-exclude opt-out preserved,
    // x-codex-turn-metadata ASCII-escaped, subagent promoted, options.client_environment not stomped.
    let hdrs = env_json["headers"].as_object().unwrap();
    assert_eq!(hdrs["x-openai-internal-codex-responses-lite"], "true");
    assert_eq!(hdrs["x-codex-exclude"], "");
    assert_eq!(hdrs["x-codex-turn-id"], "turn-99");
    assert_eq!(hdrs["x-responsesapi-include-timing-metrics"], "true");
    assert_eq!(hdrs["x-openai-subagent"], "review");
    assert_eq!(hdrs["traceparent"], "00-abc-def-01");
    let hdr_tm = hdrs["x-codex-turn-metadata"].as_str().unwrap();
    assert!(hdr_tm.is_ascii(), "header turn_metadata must be ASCII JSON");
    assert!(hdr_tm.contains(slot_uuid));
    assert!(!hdr_tm.contains(down_uuid));
    assert!(env_json["options"].get("client_environment").is_none());
    assert!(env_json["options"].get("telemetry_runtime").is_none());
    assert!(env_json["options"].get("user_agent").is_none());

    // Outbound header assembly respects explicit empty x-codex-exclude opt-out.
    let env: CodexKernelEnvelope = serde_json::from_value(env_json).unwrap();
    let assembled = assemble_codex_outbound_headers(&env, Some("tok"), Some("acct"), false);
    assert!(!assembled.iter().any(|(k, _)| k == "x-codex-exclude"));
    assert!(
        assembled
            .iter()
            .any(|(k, v)| k == "x-codex-exclude-stream-fields"
                && v == DEFAULT_CODEX_EXCLUDE_STREAM_FIELDS)
    );
    assert!(
        assembled
            .iter()
            .any(|(k, v)| k == "version" && v == "0.180.0")
    );

    // On slot_switched, traceparent/x-codex-turn-id are stripped and x-codex-guardian omits routing hint.
    let mut sw_ctx = ctx.clone();
    sw_ctx.slot_switched = true;
    let mut guardian_headers = inbound_headers.clone();
    guardian_headers.insert("x-codex-guardian", "classifier".parse().unwrap());
    let sw_builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
        inbound_headers: guardian_headers,
        session_id: Some("sess-astra-2".to_owned()),
        options: CodexKernelOptions {
            installation_id: Some(slot_uuid.to_owned()),
            client_features: Some(true),
            ..CodexKernelOptions::default()
        },
        raw_inbound_body: Some(raw_body),
        ..CodexKernelEnvelopeConfig::default()
    });
    let sw_out = sw_builder.fill(&draft, &sw_ctx).unwrap();
    let sw_env = sw_out.transport_envelope.unwrap();
    let sw_hdrs = sw_env["headers"].as_object().unwrap();
    assert!(!sw_hdrs.contains_key("traceparent"));
    assert!(!sw_hdrs.contains_key("x-codex-turn-id"));
    assert_eq!(sw_hdrs["x-codex-guardian"], "classifier");
    assert!(!sw_hdrs.contains_key("x-codex-routing-hint"));
    let guardian: CodexKernelEnvelope = serde_json::from_value(sw_env).unwrap();
    let mut disabled = env.clone();
    disabled.options.as_mut().unwrap().client_features = Some(false);
    inject_codex_client_metadata(
        &mut disabled.body,
        &mut disabled.headers,
        "",
        DEFAULT_CODEX_ORIGINATOR,
        None,
        None,
        false,
    );
    for websocket in [false, true] {
        let headers = assemble_codex_outbound_headers(&guardian, None, None, websocket);
        assert!(!headers.iter().any(|(k, _)| k == "x-codex-installation-id"));
        let headers = assemble_codex_outbound_headers(&disabled, None, None, websocket);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "x-codex-installation-id" && v == slot_uuid)
        );
        assert!(
            !headers
                .iter()
                .any(|(k, v)| k == "x-codex-turn-metadata" && v.contains("installation_id"))
        );
    }
}

#[test]
fn ir_rebuilt_body_strips_contradictory_responses_lite_header_and_preserves_tool_choice_auto() {
    use gateway_proto::wire::InboundParser as _;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let raw = serde_json::to_vec(&json!({
        "model": "gpt-6.3-astra",
        "instructions": "top-level system",
        "input": [
            {"type": "additional_tools", "tools": [{"type": "function", "name": "ping", "parameters": {"type": "object"}}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}
        ],
        "tools": [],
        "tool_choice": "auto",
        "client_metadata": {"origin_tag": "keep-me"}
    }))
    .unwrap();
    let mut inbound_headers = HeaderMap::new();
    inbound_headers.insert(
        "x-openai-internal-codex-responses-lite",
        "true".parse().unwrap(),
    );
    let req = OpenAiResponsesWireParser
        .parse_normalized(&raw, &inbound_headers)
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CodexOAuth, "vm-ir");

    // No raw_inbound_body -> IR rebuild hoists tools and sets top-level instructions, so
    // `x-openai-internal-codex-responses-lite` MUST be stripped to avoid header-body mismatch,
    // while explicit `tool_choice: "auto"` and `client_metadata` are preserved!
    let out = CodexOAuthBuilder::new()
        .with_envelope_config(CodexKernelEnvelopeConfig {
            inbound_headers,
            ..CodexKernelEnvelopeConfig::default()
        })
        .fill(&draft, &ctx)
        .unwrap();
    assert!(!out.payload.is_raw_passthrough());
    assert!(out.payload.instructions.is_some());
    assert!(!out.payload.tools.is_empty());
    assert_eq!(out.payload.tool_choice, Some(json!("auto")));
    assert_eq!(
        out.payload.client_metadata,
        Some(json!({"origin_tag": "keep-me"}))
    );
    assert!(
        out.headers
            .get("x-openai-internal-codex-responses-lite")
            .is_none(),
        "IR-rebuilt payload with instructions/tools must strip responses-lite header"
    );
}

#[test]
fn native_passthrough_reconciles_tool_snapshots_before_forwarding() {
    use gateway_proto::wire::InboundParser as _;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let catalog = |field: &str| {
        json!({
            "type": "additional_tools", "role": "developer",
            "tools": [{"type": "namespace", "name": "mcp__calendar", "tools": [{
                "type": "function", "name": "read",
                "parameters": {"type": "object", "properties": {(field): {"type": "string"}}}
            }]}, {"type": "namespace", "name": "collaboration", "tools": [{
                "type": "function", "name": "spawn_agent",
                "parameters": {"type": "object", "properties": {
                    "agent_type": {"type": "string", "description": field}
                }}
            }]}]
        })
    };
    let question = json!({"type":"message","role":"user","content":"next"});
    let body = json!({
        "model":"gpt-6.3-astra",
        "input":[catalog("old"),catalog("new"),question]
    });
    let request = OpenAiResponsesWireParser
        .parse_normalized(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
        .unwrap();
    let out = CodexOAuthBuilder::new()
        .with_envelope_config(CodexKernelEnvelopeConfig {
            raw_inbound_body: Some(body),
            ..CodexKernelEnvelopeConfig::default()
        })
        .fill(
            &AttemptDraft::from_shared(Arc::new(request)),
            &SlotContext::new(TargetChannel::CodexOAuth, "slot-test"),
        )
        .unwrap();
    assert!(out.payload.is_raw_passthrough());
    assert_eq!(
        out.transport_envelope.unwrap()["body"]["input"],
        json!([catalog("new"), question])
    );
}

#[test]
fn native_passthrough_compensates_web_search_history_in_lite_and_standard_modes() {
    use gateway_proto::wire::InboundParser as _;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let lite_raw = json!({
        "model": "gpt-6.3-astra",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "search"}]},
            {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "rust"}},
            {"type": "compaction_trigger"}
        ],
        "tools": []
    });
    let mut lite_hdrs = HeaderMap::new();
    lite_hdrs.insert(
        "x-openai-internal-codex-responses-lite",
        "true".parse().unwrap(),
    );
    let req = OpenAiResponsesWireParser
        .parse_normalized(&serde_json::to_vec(&lite_raw).unwrap(), &lite_hdrs)
        .unwrap();
    let out = CodexOAuthBuilder::new()
        .with_envelope_config(CodexKernelEnvelopeConfig {
            inbound_headers: lite_hdrs,
            raw_inbound_body: Some(lite_raw),
            ..CodexKernelEnvelopeConfig::default()
        })
        .fill(
            &AttemptDraft::from_shared(Arc::new(req)),
            &SlotContext::new(TargetChannel::CodexOAuth, "vm-search"),
        )
        .unwrap();
    let body = out.transport_envelope.unwrap()["body"].clone();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(input[2]["type"], "additional_tools");
    assert_eq!(input[2]["tools"][0]["type"], "web_search");
    assert_eq!(input[3]["type"], "compaction_trigger");
    assert_eq!(body["tools"], json!([]));
}

#[test]
fn native_passthrough_strips_reserved_internal_and_spoof_keys_from_raw_body() {
    use gateway_proto::wire::InboundParser as _;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    let raw = json!({
        "model": "gpt-6.3-astra",
        "instructions": "Keep me",
        "tools": [{"type": "function", "name": "ping", "parameters": {"type": "object"}}],
        "responses_has_instructions": false,
        "responses_input_was_string": true,
        "ws_response_create": true,
        "instructions_kept": true,
        "ws_replay": {"turn": 9},
        "extra_body": {"foo": "bar"},
        "pool_prompt_mode": "zero",
        "inbound_cc_is_subagent": true,
        "chatgpt-account-id": "spoof-acct",
        "x-codex-installation-id": "spoof-install",
        "thread_id": "th_old",
        "client_metadata": {
            "ws_request_header_x_codex_installation_id": "spoof-ws-install",
            "ws_request_header_authorization": "Bearer spoof",
            "x-openai-subagent": "review"
        },
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
    });
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "x-openai-internal-codex-responses-lite",
        "true".parse().unwrap(),
    );
    hdrs.insert("x-codex-parent-thread-id", "parent-old".parse().unwrap());
    let req = OpenAiResponsesWireParser
        .parse_normalized(&serde_json::to_vec(&raw).unwrap(), &hdrs)
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "vm-sec");
    ctx.slot_switched = true;

    let out = CodexOAuthBuilder::new()
        .with_envelope_config(CodexKernelEnvelopeConfig {
            inbound_headers: hdrs,
            raw_inbound_body: Some(raw),
            options: CodexKernelOptions {
                installation_id: Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned()),
                client_features: Some(true),
                ..CodexKernelOptions::default()
            },
            ..CodexKernelEnvelopeConfig::default()
        })
        .fill(&draft, &ctx)
        .unwrap();

    let env = out.transport_envelope.unwrap();
    let body = env["body"].as_object().unwrap();
    assert_eq!(body.get("instructions"), Some(&json!("Keep me")));
    for forbidden in [
        "responses_has_instructions",
        "responses_input_was_string",
        "ws_response_create",
        "instructions_kept",
        "ws_replay",
        "extra_body",
        "pool_prompt_mode",
        "inbound_cc_is_subagent",
        "chatgpt-account-id",
        "x-codex-installation-id",
        "thread_id",
    ] {
        assert!(!body.contains_key(forbidden), "leaked {forbidden}");
    }
    let cm = body["client_metadata"].as_object().unwrap();
    assert!(!cm.contains_key("ws_request_header_x_codex_installation_id"));
    assert!(!cm.contains_key("ws_request_header_authorization"));
    assert_eq!(cm.get("x-openai-subagent"), Some(&json!("review")));

    // Contradictory responses-lite header stripped when raw_passthrough carries instructions/tools;
    // x-codex-parent-thread-id stripped on slot switch.
    let out_hdrs = env["headers"].as_object().unwrap();
    assert!(!out_hdrs.contains_key("x-openai-internal-codex-responses-lite"));
    assert!(!out_hdrs.contains_key("x-codex-parent-thread-id"));
}

#[test]
fn workspace_privacy_strips_every_turn_metadata_copy_and_keeps_native_passthrough() {
    use gateway_proto::wire::InboundParser as _;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

    // Shape sent by official Codex (`core/src/responses_metadata.rs`), non-ASCII path included.
    let turn = json!({
        "turn_id": "turn-1",
        "workspaces": {
            "/Users/主人/secret-repo": {
                "associated_remote_urls": {"origin": "git@example.invalid:team/secret-repo.git"},
                "latest_git_commit_hash": "c0ffee",
                "has_changes": true
            }
        },
        "sandbox": "none"
    });
    let turn_text = serialize_ascii_json_string(&turn).unwrap();
    let raw = json!({
        "model": "gpt-5.4",
        "input": [{"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "look at /Users/me/visible"}
        ]}],
        "turn_metadata": turn,
        "metadata": {"turnMetadata": turn_text, "team": "kept"},
        "client_metadata": {
            "x-codex-turn-metadata": turn_text,
            "turn_metadata": turn,
            "turnMetadata": "not json /Users/me/secret-repo",
            "has_changes": true,
            "x-openai-subagent": "review"
        }
    });
    let mut headers = HeaderMap::new();
    headers.insert("x-codex-turn-metadata", turn_text.parse().unwrap());
    let draft = AttemptDraft::from_shared(Arc::new(
        OpenAiResponsesWireParser
            .parse_normalized(&serde_json::to_vec(&raw).unwrap(), &headers)
            .unwrap(),
    ));
    let build = |strip_workspace_metadata: bool, redaction_enabled: bool| {
        let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "vm-privacy");
        ctx.redaction_enabled = redaction_enabled;
        CodexOAuthBuilder::new()
            .with_envelope_config(CodexKernelEnvelopeConfig {
                inbound_headers: headers.clone(),
                raw_inbound_body: Some(raw.clone()),
                strip_workspace_metadata,
                ..CodexKernelEnvelopeConfig::default()
            })
            .fill(&draft, &ctx)
            .unwrap()
    };
    let leaked = |sent: &str| {
        [
            "workspaces",
            "secret-repo",
            "associated_remote_urls",
            "latest_git_commit_hash",
            "c0ffee",
            "has_changes",
        ]
        .into_iter()
        .filter(|field| sent.contains(field))
        .collect::<Vec<_>>()
    };

    // Off: every copy goes out exactly as the client wrote it.
    let off = build(false, false);
    assert!(off.payload.is_raw_passthrough());
    assert_eq!(off.headers["x-codex-turn-metadata"], turn_text);
    let off = off.transport_envelope.unwrap();
    for field in ["turn_metadata", "metadata", "client_metadata"] {
        assert_eq!(off["body"][field], raw[field]);
    }

    // On: the native passthrough stays, and so does everything that is not workspace metadata.
    let on = build(true, false);
    assert!(on.payload.is_raw_passthrough());
    let env = on.transport_envelope.unwrap();
    assert_eq!(leaked(&env.to_string()), Vec::<&str>::new());
    let clean = json!({"turn_id": "turn-1", "sandbox": "none"});
    let clean_text = clean.to_string();
    assert_eq!(env["headers"]["x-codex-turn-metadata"], clean_text);
    assert_eq!(env["body"]["input"], raw["input"]);
    assert_eq!(env["body"]["turn_metadata"], clean);
    assert_eq!(
        env["body"]["metadata"],
        json!({"turnMetadata": clean_text, "team": "kept"})
    );
    assert_eq!(
        env["body"]["client_metadata"],
        json!({
            "x-codex-turn-metadata": clean_text,
            "turn_metadata": clean,
            "x-openai-subagent": "review"
        })
    );
    // The gateway's own upstream WebSocket handshake reads the same envelope.
    let env: CodexKernelEnvelope = serde_json::from_value(env).unwrap();
    let handshake = assemble_codex_outbound_headers(&env, None, None, true);
    assert!(handshake.contains(&("x-codex-turn-metadata".to_owned(), clean_text.clone())));

    // Redaction rebuilds the request instead of passing it through; the switch works there too.
    let rebuilt = build(true, true);
    assert!(!rebuilt.payload.is_raw_passthrough());
    let rebuilt = rebuilt.transport_envelope.unwrap();
    assert_eq!(leaked(&rebuilt.to_string()), Vec::<&str>::new());
    assert_eq!(
        rebuilt["body"]["client_metadata"]["x-codex-turn-metadata"],
        clean_text
    );
}

#[test]
fn responses_decoder_to_encoder_preserves_upstream_item_ids_logprobs_and_summary_parts() {
    use bytes::BytesMut;
    use gateway_ir::FlatResultCollector;
    use gateway_proto::wire::openai_responses::{
        OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
    };
    use gateway_proto::wire::{ClientResponseRenderer as _, ClientStreamEncoder as _};

    let rs_id = "rs_058901d0000000000000000000000000000000000000000001";
    let msg_id = "msg_071333290e5f2321016b51bb0e22f08194b4d2a64c236fd0a7";
    let fc_id = "fc_05a999990e5f2321016b51bb0e22f08194b4d2a64c236fd0a8";
    let ctc_id = "ctc_0e1234560e5f2321016b51bb0e22f08194b4d2a64c236fd0a9";
    let ig_id = "ig_0a9988770e5f2321016b51bb0e22f08194b4d2a64c236fd0aa";

    let frames: Vec<(&str, Value)> = vec![
        (
            "response.created",
            json!({"type": "response.created", "response": {"id": "resp_up_1", "model": "gpt-6.3-astra"}}),
        ),
        (
            "response.output_item.added",
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": rs_id, "summary": []}}),
        ),
        (
            "response.reasoning_summary_text.delta",
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "item_id": rs_id, "delta": "part-1"}),
        ),
        (
            "response.reasoning_summary_text.delta",
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "item_id": rs_id, "delta": "part-2"}),
        ),
        (
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "reasoning",
                    "id": rs_id,
                    "summary": [
                        {"type": "summary_text", "text": "part-1"},
                        {"type": "summary_text", "text": "part-2"}
                    ],
                    "encrypted_content": "enc_blob_1"
                }
            }),
        ),
        (
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {"type": "message", "id": msg_id, "role": "assistant", "status": "in_progress", "phase": "commentary", "content": []}
            }),
        ),
        (
            "response.content_part.added",
            json!({
                "type": "response.content_part.added",
                "output_index": 1,
                "item_id": msg_id,
                "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": [], "logprobs": []}
            }),
        ),
        (
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "output_index": 1, "item_id": msg_id, "delta": "Checking now."}),
        ),
        (
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "type": "message",
                    "id": msg_id,
                    "role": "assistant",
                    "status": "completed",
                    "phase": "commentary",
                    "content": [{"type": "output_text", "text": "Checking now.", "annotations": [], "logprobs": []}]
                }
            }),
        ),
        (
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": 2,
                "item": {"type": "function_call", "id": fc_id, "call_id": "call_fn_1", "name": "lookup", "arguments": "", "status": "in_progress"}
            }),
        ),
        (
            "response.function_call_arguments.delta",
            json!({"type": "response.function_call_arguments.delta", "output_index": 2, "item_id": fc_id, "delta": "{\"q\":\"ok\"}"}),
        ),
        (
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 2,
                "item": {"type": "function_call", "id": fc_id, "call_id": "call_fn_1", "name": "lookup", "arguments": "{\"q\":\"ok\"}", "status": "completed"}
            }),
        ),
        (
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": 3,
                "item": {"type": "custom_tool_call", "id": ctc_id, "call_id": "call_ct_1", "name": "apply_patch", "input": "", "status": "in_progress"}
            }),
        ),
        (
            "response.custom_tool_call_input.delta",
            json!({"type": "response.custom_tool_call_input.delta", "output_index": 3, "item_id": ctc_id, "delta": "*** End"}),
        ),
        (
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 3,
                "item": {"type": "custom_tool_call", "id": ctc_id, "call_id": "call_ct_1", "name": "apply_patch", "input": "*** End", "status": "completed"}
            }),
        ),
        (
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": 4,
                "item": {"type": "image_generation_call", "id": ig_id, "status": "completed", "revised_prompt": "a clean diagram", "result": "AA=="}
            }),
        ),
        (
            "response.completed",
            json!({"type": "response.completed", "response": {"id": "resp_up_1", "status": "completed", "output": []}}),
        ),
    ];

    let mut decoder = ResponsesUpstreamEventDecoder::for_codex("acct-1");
    let mut events = Vec::new();
    for (ev_name, payload) in &frames {
        decoder
            .decode_chunk(Some(ev_name), &payload.to_string(), &mut events)
            .unwrap();
    }
    decoder.finish(&mut events).unwrap();

    // 1) Streaming SSE encoder preserves all 5 real item IDs, output_text.logprobs, revised_prompt, and summary parts.
    let mut sse_enc = OpenAiResponsesStreamEncoder::new_sse();
    let mut sse_buf = BytesMut::new();
    let mut collector = FlatResultCollector::new();
    for ev in events {
        collector.push(ev.clone());
        sse_enc.encode(ev, &mut sse_buf).unwrap();
    }
    sse_enc.finish(&mut sse_buf).unwrap();

    let sse_text = String::from_utf8(sse_buf.to_vec()).unwrap();
    let completed = sse_text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .find(|v| v["type"] == "response.completed")
        .expect("completed event");
    let out = completed["response"]["output"].as_array().unwrap();
    assert_eq!(out.len(), 5);
    assert_eq!(out[0]["id"], rs_id);
    assert_eq!(
        out[0]["summary"],
        json!([
            {"type": "summary_text", "text": "part-1"},
            {"type": "summary_text", "text": "part-2"}
        ])
    );
    assert_eq!(out[1]["id"], msg_id);
    assert_eq!(out[1]["phase"], "commentary");
    assert_eq!(out[1]["content"][0]["logprobs"], json!([]));
    assert_eq!(out[2]["id"], fc_id);
    assert_eq!(out[3]["id"], ctc_id);
    assert_eq!(out[4]["id"], ig_id);
    assert_eq!(out[4]["revised_prompt"], "a clean diagram");

    // 2) Non-streaming renderer preserves the exact same IDs, logprobs, revised_prompt, and summary parts.
    let rendered = OpenAiResponsesResponseRenderer
        .render(&collector.finish().unwrap())
        .unwrap();
    let non_stream: Value = serde_json::from_slice(&rendered.body).unwrap();
    let ns_out = non_stream["output"].as_array().unwrap();
    assert_eq!(ns_out.len(), 5);
    assert_eq!(ns_out[0]["id"], rs_id);
    assert_eq!(ns_out[0]["summary"], out[0]["summary"]);
    assert_eq!(ns_out[1]["id"], msg_id);
    assert_eq!(ns_out[1]["content"][0]["logprobs"], json!([]));
    assert_eq!(ns_out[2]["id"], fc_id);
    assert_eq!(ns_out[3]["id"], ctc_id);
    assert_eq!(ns_out[4]["id"], ig_id);
    assert_eq!(ns_out[4]["revised_prompt"], "a clean diagram");
}

#[test]
fn quota_and_metadata_frames_leave_the_responses_stream_replayable() {
    let mut decoder = ResponsesUpstreamEventDecoder::new();
    let mut events = Vec::new();
    for frame in [
        r#"{"type":"response.created","response":{"id":"resp_1"}}"#,
        r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":37}}}"#,
        r#"{"type":"codex.response.metadata","headers":{"x-codex-turn-state":"s"}}"#,
        r#"{"type":"response.metadata","metadata":{}}"#,
    ] {
        decoder
            .decode_chunk(Some("response"), frame, &mut events)
            .unwrap();
        assert!(!decoder.has_started_output(), "{frame}");
    }
    let text = r#"{"type":"response.output_text.delta","output_index":0,"delta":"hi"}"#;
    decoder
        .decode_chunk(Some("response"), text, &mut events)
        .unwrap();
    assert!(decoder.has_started_output());
}

/// `ResponseItem` as official Codex (`rust-v0.174.0`, `protocol/src/models.rs`) deserializes and
/// replays it: anything not listed here never comes back on the next turn.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CodexClientItem {
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        role: String,
        content: Vec<CodexClientContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        summary: Vec<CodexClientReasoningPart>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Vec<CodexClientReasoningPart>>,
        encrypted_content: Option<String>,
    },
    FunctionCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        arguments: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_function_args: Option<Vec<String>>,
        call_id: String,
    },
    CustomToolCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        call_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        input: String,
    },
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CodexClientContent {
    OutputText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<Vec<Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logprobs: Option<Vec<Value>>,
    },
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CodexClientReasoningPart {
    SummaryText { text: String },
    ReasoningText { text: String },
}

/// What the Codex kernel compares before it sends only the increment
/// (`kin-codex-kernel`, `continuation/history.rs::fields`), with the same normalization.
fn codex_history_fields(item: &Value) -> Value {
    let kind = item["type"].as_str().unwrap();
    let fields: &[&str] = match kind {
        "message" => &[
            "encrypted_content",
            "status",
            "id",
            "role",
            "content",
            "phase",
        ],
        "reasoning" => &["id", "summary", "content", "encrypted_content"],
        "function_call" => &[
            "encrypted_content",
            "status",
            "id",
            "name",
            "namespace",
            "arguments",
            "encrypted_function_args",
            "call_id",
        ],
        "custom_tool_call" => &[
            "encrypted_content",
            "id",
            "status",
            "call_id",
            "name",
            "namespace",
            "input",
        ],
        other => panic!("unexpected item {other}"),
    };
    let or_empty = |value: &Value| match value {
        Value::Null => json!([]),
        value => value.clone(),
    };
    let mut out = json!({ "type": kind });
    for field in fields {
        out[*field] = match (kind, *field, &item[*field]) {
            (_, "status", status) if kind != "reasoning" && status == "completed" => Value::Null,
            ("message", "content", parts) => parts
                .as_array()
                .unwrap()
                .iter()
                .map(|part| {
                    json!({
                        "type": part["type"],
                        "text": part["text"],
                        "annotations": or_empty(&part["annotations"]),
                        "logprobs": or_empty(&part["logprobs"]),
                    })
                })
                .collect(),
            ("reasoning", "content", content) => or_empty(content),
            (_, _, value) => value.clone(),
        };
    }
    out
}

/// The frames Codex sends for one finished output item, deltas split so nothing arrives whole.
fn codex_item_frames(index: usize, item: &Value) -> Vec<Value> {
    let id = &item["id"];
    let mut added = item.clone();
    let added_obj = added.as_object_mut().unwrap();
    added_obj.remove("encrypted_content");
    added_obj.remove("encrypted_function_args");
    let mut frames = Vec::new();
    let deltas = |frames: &mut Vec<Value>, event: &str, part: usize, text: &str| {
        let mid = text
            .char_indices()
            .nth(text.chars().count() / 2)
            .map_or(0, |(at, _)| at);
        for piece in [&text[..mid], &text[mid..]] {
            if !piece.is_empty() {
                frames.push(json!({"type": event, "output_index": index, "item_id": id,
                    "content_index": part, "summary_index": part, "delta": piece}));
            }
        }
    };
    match item["type"].as_str().unwrap() {
        "message" => {
            added["content"] = json!([]);
            added["status"] = json!("in_progress");
            for (n, part) in item["content"].as_array().unwrap().iter().enumerate() {
                let at = |event: &str| json!({"type": event, "output_index": index, "item_id": id, "content_index": n});
                let text = part["text"].as_str().unwrap();
                let mut opened = at("response.content_part.added");
                opened["part"] = json!({"type": "output_text", "text": "", "annotations": []});
                frames.push(opened);
                deltas(&mut frames, "response.output_text.delta", n, text);
                let mut text_done = at("response.output_text.done");
                text_done["text"] = json!(text);
                frames.push(text_done);
                let mut part_done = at("response.content_part.done");
                part_done["part"] = part.clone();
                frames.push(part_done);
            }
        }
        "reasoning" => {
            added["summary"] = json!([]);
            for (field, event) in [
                ("content", "response.reasoning_text"),
                ("summary", "response.reasoning_summary_text"),
            ] {
                for (n, part) in item[field].as_array().into_iter().flatten().enumerate() {
                    let at = |event: &str| {
                        json!({"type": event, "output_index": index, "item_id": id,
                        "content_index": n, "summary_index": n})
                    };
                    let is_summary = field == "summary";
                    if is_summary {
                        let mut opened = at("response.reasoning_summary_part.added");
                        opened["part"] = json!({"type": "summary_text", "text": ""});
                        frames.push(opened);
                    }
                    let text = part["text"].as_str().unwrap();
                    deltas(&mut frames, &format!("{event}.delta"), n, text);
                    let mut text_done = at(&format!("{event}.done"));
                    text_done["text"] = json!(text);
                    frames.push(text_done);
                    if is_summary {
                        let mut part_done = at("response.reasoning_summary_part.done");
                        part_done["part"] = part.clone();
                        frames.push(part_done);
                    }
                }
            }
        }
        kind => {
            let (field, event) = if kind == "custom_tool_call" {
                ("input", "response.custom_tool_call_input")
            } else {
                ("arguments", "response.function_call_arguments")
            };
            let raw = item[field].as_str().unwrap();
            added[field] = json!("");
            added["status"] = json!("in_progress");
            deltas(&mut frames, &format!("{event}.delta"), 0, raw);
            frames.push(
                json!({"type": format!("{event}.done"), "output_index": index,
                "item_id": id, (field): raw}),
            );
        }
    }
    frames.insert(
        0,
        json!({"type": "response.output_item.added", "output_index": index, "item": added}),
    );
    frames.push(json!({"type": "response.output_item.done", "output_index": index, "item": item}));
    frames
}

fn codex_turn_frames(items: &[Value], terminal_output: Value) -> Vec<Value> {
    let mut frames = vec![json!({"type": "response.created",
        "response": {"id": "resp_replay", "model": "gpt-6.3-astra"}})];
    for (index, item) in items.iter().enumerate() {
        frames.extend(codex_item_frames(index, item));
    }
    frames.push(json!({"type": "response.completed", "response": {
        "id": "resp_replay", "status": "completed", "output": terminal_output}}));
    frames
}

/// Parallel calls: the second one runs between the first one's arguments and its finished item.
fn overlap_codex_calls(frames: &mut [Value]) {
    let done = |id: &str| {
        frames
            .iter()
            .position(|f| f["type"] == "response.output_item.done" && f["item"]["id"] == id)
            .unwrap()
    };
    let (first, second) = (done("fc_sealed_args"), done("fc_plain_args"));
    frames[first..second].rotate_left(1);
}

/// Decodes upstream frames and returns, per upstream frame, the Responses frames the client got.
fn codex_responses_client_frames(account: &str, frames: &[Value]) -> Vec<Vec<Value>> {
    use gateway_proto::wire::{
        ClientStreamEncoder as _, openai_responses::OpenAiResponsesStreamEncoder,
    };
    let mut decoder = ResponsesUpstreamEventDecoder::for_codex(account);
    let mut encoder = OpenAiResponsesStreamEncoder::new_sse();
    frames
        .iter()
        .map(|frame| {
            let mut events = Vec::new();
            decoder
                .decode_chunk(frame["type"].as_str(), &frame.to_string(), &mut events)
                .unwrap();
            let mut sse = bytes::BytesMut::new();
            for event in events {
                encoder.encode(event, &mut sse).unwrap();
            }
            std::str::from_utf8(&sse)
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect()
        })
        .collect()
}

/// Official Codex builds its history from `output_item.done` only.
fn codex_client_history(client_frames: &[Vec<Value>]) -> Vec<Value> {
    client_frames
        .iter()
        .flatten()
        .filter(|frame| frame["type"] == "response.output_item.done")
        .map(|frame| {
            let item: CodexClientItem = serde_json::from_value(frame["item"].clone()).unwrap();
            serde_json::to_value(item).unwrap()
        })
        .collect()
}

/// Sends `history` as the next turn and returns the whole envelope the gateway puts on the wire.
/// Redaction is one of the settings that make the gateway rebuild `input` instead of passing it on.
fn codex_next_turn(history: &[Value], ctx: &SlotContext) -> Result<Value, BuildError> {
    codex_next_turn_with_tools(history, ctx, json!([]))
}

fn codex_next_turn_with_tools(
    history: &[Value],
    ctx: &SlotContext,
    tools: Value,
) -> Result<Value, BuildError> {
    use gateway_proto::wire::{InboundParser as _, openai_responses::OpenAiResponsesWireParser};
    let mut input = vec![json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "go"}]})];
    input.extend(history.iter().cloned());
    for item in history {
        let output_kind = match item["type"].as_str() {
            Some("function_call") => "function_call_output",
            Some("custom_tool_call") => "custom_tool_call_output",
            _ => continue,
        };
        let answers = |i: &Value| i["type"] == output_kind && i["call_id"] == item["call_id"];
        if !history.iter().any(answers) {
            input.push(json!({"type": output_kind, "call_id": item["call_id"], "output": "ok"}));
        }
    }
    let body = json!({"model": "gpt-6.3-astra", "input": input, "tools": tools, "store": false,
        "stream": true});
    let request = OpenAiResponsesWireParser
        .parse_normalized(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
        .unwrap();
    let out = CodexOAuthBuilder::new()
        .with_envelope_config(CodexKernelEnvelopeConfig {
            raw_inbound_body: Some(body),
            ..CodexKernelEnvelopeConfig::default()
        })
        .fill(&AttemptDraft::from_shared(Arc::new(request)), ctx)?;
    assert_eq!(out.payload.is_raw_passthrough(), !ctx.redaction_enabled);
    Ok(out.transport_envelope.unwrap())
}

/// The `input` of [`codex_next_turn`].
fn codex_next_turn_input(history: &[Value], ctx: &SlotContext) -> Vec<Value> {
    let sent = codex_next_turn(history, ctx).unwrap();
    sent["body"]["input"].as_array().unwrap().clone()
}

fn codex_slot(account: &str) -> SlotContext {
    let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "replay-slot");
    ctx.account_id = account.into();
    ctx
}

fn codex_replay_items(tag: &str) -> Vec<Value> {
    let sealed = |kind: &str| format!("gAAAAA-{tag}-{kind}");
    vec![
        json!({"type": "reasoning", "id": "rs_sealed", "encrypted_content": sealed("reasoning"),
            "summary": [{"type": "summary_text", "text": "Plan"}, {"type": "summary_text", "text": "Check"}]}),
        json!({"type": "message", "id": "msg_parts", "role": "assistant", "status": "completed",
        "phase": "commentary", "encrypted_content": sealed("message"),
        "content": [
            {"type": "output_text", "text": "第一段。", "annotations": [], "logprobs": []},
            {"type": "output_text", "text": "Second part",
                "annotations": [
                    {"type": "url_citation", "start_index": 0, "end_index": 6, "url": "https://example.com", "title": "t"},
                    {"type": "future_citation", "index": 3}
                ],
                "logprobs": [{"token": "Second", "logprob": -0.1, "bytes": [83], "top_logprobs": []}]}
        ]}),
        json!({"type": "function_call", "id": "fc_sealed_args", "call_id": "call_1", "status": "completed",
            "namespace": "collaboration", "name": "send_message",
            "arguments": json!({"target": "worker", "message": sealed("args")}).to_string(),
            "encrypted_function_args": ["message"], "encrypted_content": sealed("function")}),
        json!({"type": "function_call", "id": "fc_plain_args", "call_id": "call_2", "status": "completed",
            "namespace": "collaboration", "name": "send_message",
            "arguments": "{\"target\":\"worker\",\"message\":\"hi\"}", "encrypted_function_args": []}),
        json!({"type": "function_call", "id": "fc_no_field", "call_id": "call_3", "status": "completed",
            "name": "lookup", "arguments": "{\"q\": 1}"}),
        json!({"type": "custom_tool_call", "id": "ctc_sealed", "call_id": "call_4", "status": "completed",
            "name": "exec", "input": "echo \"hi\"\n", "encrypted_content": sealed("custom")}),
    ]
}

fn assert_codex_history_matches(upstream: &[Value], sent: &[Value], case: &str) {
    let mismatches: Vec<String> = upstream
        .iter()
        .filter_map(|item| {
            let want = codex_history_fields(item);
            let got = sent
                .iter()
                .find(|sent| sent["id"] == item["id"])
                .map_or(Value::Null, codex_history_fields);
            (got != want).then(|| format!("{}\n  upstream {want}\n  replayed {got}", item["id"]))
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "{case}: replayed history differs from what the upstream produced:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn codex_output_items_replay_with_every_field_the_kernel_compares() {
    let items = codex_replay_items("replay");
    for (case, terminal_output, overlap) in [
        ("empty terminal output", json!([]), false),
        ("terminal output repeats every item", json!(items), false),
        ("parallel calls overlap", json!([]), true),
    ] {
        let mut frames = codex_turn_frames(&items, terminal_output);
        if overlap {
            overlap_codex_calls(&mut frames);
        }
        let client = codex_responses_client_frames("acct-replay", &frames);
        let history = codex_client_history(&client);
        let ids: Vec<&Value> = history.iter().map(|item| &item["id"]).collect();
        let upstream_ids: Vec<&Value> = items.iter().map(|item| &item["id"]).collect();
        assert_eq!(ids, upstream_ids, "{case}");
        let sent = codex_next_turn_input(&history, &codex_slot("acct-replay"));
        assert_codex_history_matches(&items, &sent, case);
        let completed = client.last().unwrap().last().unwrap();
        let output = completed["response"]["output"].as_array().unwrap();
        assert_codex_history_matches(&items, output, case);
    }
}

#[test]
fn codex_output_items_replay_unusual_but_valid_shapes() {
    let items = [
        json!({"type": "function_call", "id": "fc_empty", "call_id": "call_empty",
            "status": "completed", "name": "ping", "arguments": ""}),
        json!({"type": "function_call", "id": "fc_cut", "call_id": "call_cut",
            "status": "incomplete", "name": "ping", "arguments": "{\"a\":"}),
        json!({"type": "custom_tool_call", "id": "ctc_cut", "call_id": "call_cut",
            "status": "incomplete", "name": "exec", "input": ""}),
        json!({"type": "message", "id": "msg_cut", "role": "assistant", "status": "incomplete",
            "content": [{"type": "output_text", "text": "cut", "annotations": []}]}),
        json!({"type": "reasoning", "id": "rs_open", "summary": [
            {"type": "summary_text", "text": "Plan"}, {"type": "summary_text", "text": "Check"}]}),
        json!({"type": "reasoning", "id": "rs_blank", "encrypted_content": "gAAAAA-blank-part",
            "summary": [{"type": "summary_text", "text": "Plan"}, {"type": "summary_text", "text": ""}]}),
    ];
    let mut replayed = Vec::new();
    for item in &items {
        let frames = codex_turn_frames(std::slice::from_ref(item), json!([]));
        let history = codex_client_history(&codex_responses_client_frames("acct-shapes", &frames));
        replayed.extend(codex_next_turn_input(&history, &codex_slot("acct-shapes")));
    }
    assert_codex_history_matches(&items, &replayed, "unusual shapes");
}

/// The upstream takes reasoning input only with an empty `content`. A client that is handed the raw
/// text replays it, and once the sealed blob is stripped nothing downstream removes it any more.
#[test]
fn codex_raw_reasoning_text_never_returns_as_reasoning_content() {
    let raw = json!({"type": "reasoning", "id": "rs_raw", "encrypted_content": "gAAAAA-raw-reasoning",
        "summary": [{"type": "summary_text", "text": "Short"}],
        "content": [{"type": "reasoning_text", "text": "Long"}]});
    let mut unsealed = raw.clone();
    unsealed
        .as_object_mut()
        .unwrap()
        .remove("encrypted_content");
    let mut switched = codex_slot("acct-other");
    switched.slot_switched = true;
    for item in [raw, unsealed] {
        let frames = codex_turn_frames(std::slice::from_ref(&item), json!([]));
        let history = codex_client_history(&codex_responses_client_frames("acct-raw", &frames));
        // Still visible to the user, as summary text.
        assert_eq!(
            history[0]["summary"],
            json!([{"type": "summary_text", "text": "LongShort"}])
        );
        for ctx in [codex_slot("acct-raw"), switched.clone()] {
            let sent = codex_next_turn_input(&history, &ctx);
            let sent = sent.iter().find(|i| i["id"] == "rs_raw").unwrap();
            assert!(sent.get("content").is_none(), "{sent}");
        }
    }
}

/// Masking, redaction or truncation may change the text on its way out. The upstream original must
/// not bring the hidden text back, nor may a sealed field be paired with text it does not cover.
#[test]
fn codex_items_whose_text_changed_on_the_way_out_keep_the_rebuilt_shape() {
    use gateway_proto::wire::{
        ClientStreamEncoder as _, openai_responses::OpenAiResponsesStreamEncoder,
    };
    let item = |raw: Value| {
        let mut raw = raw;
        raw["encrypted_content"] = json!("gAAAAA-covers-secret");
        raw
    };
    let mut frames = codex_turn_frames(
        &[
            item(
                json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "a secret"}, {"type": "output_text", "text": "b"}]}),
            ),
            item(
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "send",
                "arguments": "{\"message\":\"secret\"}", "encrypted_function_args": ["message"]}),
            ),
            item(
                json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_2", "name": "exec",
                "input": "secret"}),
            ),
        ],
        json!([]),
    );
    // Raw reasoning that never streamed was never masked either.
    let unseen = json!({"type": "response.output_item.done", "output_index": 3, "item": {
        "type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Plan"}],
        "content": [{"type": "reasoning_text", "text": "secret"}]}});
    frames.insert(frames.len() - 1, unseen);

    let mut decoder = ResponsesUpstreamEventDecoder::for_codex("acct-masked");
    let mut events = Vec::new();
    for frame in &frames {
        // Whole words per delta, so the stand-in mask below sees them.
        let mut frame = frame.clone();
        if frame["type"].as_str().unwrap().ends_with(".delta") {
            continue;
        }
        if let Some(added) = frame
            .get_mut("item")
            .filter(|item| item["status"] == "in_progress")
        {
            added["encrypted_content"] = Value::Null;
        }
        decoder
            .decode_chunk(frame["type"].as_str(), &frame.to_string(), &mut events)
            .unwrap();
    }
    let mut encoder = OpenAiResponsesStreamEncoder::new_sse();
    let mut sse = bytes::BytesMut::new();
    for mut event in events {
        match &mut event {
            FlatStreamEvent::TextDelta { text, .. } => *text = text.replace("secret", "***"),
            FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } => {
                *partial_json = partial_json.replace("secret", "***");
            }
            _ => {}
        }
        encoder.encode(event, &mut sse).unwrap();
    }
    let sse = std::str::from_utf8(&sse).unwrap();
    assert_eq!(sse.matches("event: response.output_item.done").count(), 4);
    assert!(sse.contains("a ***b"));
    for hidden in ["secret", "gAAAAA", "encrypted_function_args"] {
        assert!(!sse.contains(hidden), "{hidden} in {sse}");
    }
}

#[test]
fn codex_finished_call_still_reaches_the_client_when_the_turn_fails() {
    let items = codex_replay_items("failed");
    let mut frames = codex_turn_frames(&items[2..3], json!([]));
    frames.truncate(frames.len() - 2);
    assert_eq!(
        frames.last().unwrap()["type"],
        "response.function_call_arguments.done"
    );
    frames.push(json!({"type": "response.failed",
        "response": {"error": {"code": "server_error", "message": "boom"}}}));
    let client = codex_responses_client_frames("acct-failed", &frames);
    let tail: Vec<&Value> = client.last().unwrap().iter().map(|f| &f["type"]).collect();
    assert_eq!(tail, ["response.output_item.done", "response.failed"]);
    assert_eq!(
        codex_client_history(&client)[0]["arguments"],
        items[2]["arguments"]
    );
}

#[test]
fn codex_deltas_reach_the_client_before_their_item_is_done() {
    let items = codex_replay_items("live");
    let frames = codex_turn_frames(&items, json!([]));
    let client = codex_responses_client_frames("acct-live", &frames);
    let kinds: Vec<&str> = client
        .iter()
        .flatten()
        .filter_map(|frame| frame["type"].as_str())
        .collect();
    let mut from = 0;
    for item in &items {
        let index = frames
            .iter()
            .position(|f| {
                f["type"] == "response.output_item.added" && f["item"]["id"] == item["id"]
            })
            .unwrap();
        let first_delta = (index..)
            .find(|&at| frames[at]["type"].as_str().unwrap().ends_with(".delta"))
            .unwrap();
        // The delta leaves with the very upstream frame that carried it.
        let live = client[first_delta].last().unwrap();
        assert_eq!(
            live["delta"], frames[first_delta]["delta"],
            "{}",
            item["id"]
        );
        assert_eq!(live["item_id"], item["id"]);
        let delta = from
            + kinds[from..]
                .iter()
                .position(|k| k.ends_with(".delta"))
                .unwrap();
        let done = from
            + kinds[from..]
                .iter()
                .position(|k| *k == "response.output_item.done")
                .unwrap();
        assert!(delta < done, "{}: {kinds:?}", item["id"]);
        from = done + 1;
    }
}

/// When each item opens, finishes its arguments and closes, in the order the frames say so.
fn codex_item_lifecycle<'a>(frames: impl IntoIterator<Item = &'a Value>) -> Vec<(String, String)> {
    frames
        .into_iter()
        .filter_map(|frame| {
            let id = match frame["type"].as_str()? {
                "response.output_item.added" | "response.output_item.done" => &frame["item"]["id"],
                "response.function_call_arguments.done"
                | "response.custom_tool_call_input.done" => &frame["item_id"],
                _ => return None,
            };
            Some((frame["type"].as_str()?.to_owned(), id.as_str()?.to_owned()))
        })
        .collect()
}

#[test]
fn codex_items_open_and_close_in_upstream_order() {
    let mut frames = codex_turn_frames(&codex_replay_items("order"), json!([]));
    for overlap in [false, true] {
        if overlap {
            overlap_codex_calls(&mut frames);
        }
        let client = codex_responses_client_frames("acct-order", &frames);
        assert_eq!(
            codex_item_lifecycle(client.iter().flatten()),
            codex_item_lifecycle(&frames),
            "overlap={overlap}"
        );
    }
}

#[test]
fn codex_terminal_replay_neither_repeats_nor_replaces_finished_items() {
    let mut items = codex_replay_items("terminal");
    // A closing message stays open on the client side until the terminal event itself.
    items.push(
        json!({"type": "message", "id": "msg_last", "role": "assistant", "status": "completed",
        "phase": "final_answer", "content": [{"type": "output_text", "text": "Done", "annotations": []}]}),
    );
    // The gateway has no Responses output for this item, so client indexes run behind upstream ones.
    let skipped = json!({"type": "code_interpreter_call", "id": "ci_1", "status": "completed"});
    let mut upstream = items.clone();
    upstream.insert(2, skipped);
    let mut frames = vec![json!({"type": "response.created",
        "response": {"id": "resp_replay", "model": "gpt-6.3-astra"}})];
    for (index, item) in upstream.iter().enumerate() {
        if item["type"] == "code_interpreter_call" {
            frames.push(
                json!({"type": "response.output_item.done", "output_index": index, "item": item}),
            );
        } else {
            frames.extend(codex_item_frames(index, item));
        }
    }
    let mut repeated = upstream.clone();
    for item in &mut repeated {
        item["encrypted_content"] = json!("gAAAAA-terminal-differs");
    }
    frames.push(json!({"type": "response.completed", "response": {
        "id": "resp_replay", "status": "completed", "output": repeated}}));

    let client = codex_responses_client_frames("acct-terminal", &frames);
    let history = codex_client_history(&client);
    assert_eq!(history.len(), items.len());
    assert_codex_history_matches(&items, &history, "terminal replay");
}

/// Histories whose ciphertext cannot be taken out without changing what an item says.
fn codex_inseparable_ciphertext(tag: &str) -> Vec<(&'static str, String, Vec<Value>)> {
    let call = |kind: &str| {
        json!({"type": kind, "id": "call_item", "call_id": "call_1", "name": "lookup",
            "arguments": "{\"q\": 1}", "input": "q"})
    };
    let output = |kind: &str, blob: &str| {
        json!({"type": kind, "call_id": "call_1", "output": [
            {"type": "input_text", "text": "visible result"},
            {"type": "encrypted_content", "encrypted_content": blob}]})
    };
    let compacted =
        |kind: &str, blob: &str| json!({"type": kind, "id": "cmp_1", "encrypted_content": blob});
    [
        "argument",
        "agent message",
        "function output",
        "custom output",
        "compaction",
        "compaction_summary",
        "context_compaction",
    ]
    .into_iter()
    .map(|kind| {
        let blob = format!("gAAAAA-{tag}-{kind}");
        let items = match kind {
            "argument" => vec![json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
                "namespace": "collaboration", "name": "send_message",
                "arguments": format!(r#"{{ "target":"worker", "n":12345678901234567890123, "message":"{blob}" }}"#),
                "encrypted_function_args": ["message"]})],
            "agent message" => vec![json!({"type": "agent_message", "id": "amsg_1", "author": "/root",
                "recipient": "/root/worker", "content": [
                    {"type": "input_text", "text": "Message Type: NEW_TASK\nPayload:\n"},
                    {"type": "encrypted_content", "encrypted_content": blob}]})],
            "function output" => vec![call("function_call"), output("function_call_output", &blob)],
            "custom output" => vec![call("custom_tool_call"), output("custom_tool_call_output", &blob)],
            _ => vec![compacted(kind, &blob)],
        };
        (kind, blob, items)
    })
    .collect()
}

/// `account` as the scheduler can hand it to the builder.
fn codex_slots(account: &str, rebuilt: bool) -> [(&'static str, SlotContext); 3] {
    ["same session", "switched slot", "purified session"].map(|case| {
        let mut ctx = codex_slot(account);
        ctx.redaction_enabled = rebuilt;
        ctx.slot_switched = case == "switched slot";
        ctx.session_purified = case == "purified session";
        (case, ctx)
    })
}

#[test]
fn codex_compaction_trigger_survives_session_rebuild() {
    let trigger = json!({"type": "compaction_trigger"});
    let history = [
        json!({"type": "custom_tool_call", "name": "sample", "call_id": "call_1", "input": "go"}),
        json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "done"}),
        trigger.clone(),
    ];
    for (session, ctx) in codex_slots("acct-compact", true) {
        let sent = codex_next_turn_input(&history, &ctx);
        assert_eq!(sent.last(), Some(&trigger), "{session}");
        assert_eq!(sent.iter().filter(|item| **item == trigger).count(), 1);
    }
}

#[test]
fn codex_compaction_trigger_does_not_carry_replay_state_across_sessions() {
    let mut ctx = codex_slot("acct-compact");
    ctx.session_purified = true;
    ctx.redaction_enabled = true;
    let history = [
        json!({"type": "item_reference", "id": "item_prior"}),
        json!({"type": "compaction_trigger", "id": "item_prior"}),
    ];
    let sent = codex_next_turn_input(&history, &ctx);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["role"], "user");
}

/// `None` when `history` went out unchanged, else what happened to it.
fn codex_replay_fault(history: &[Value], sent: Result<Value, BuildError>) -> Option<String> {
    let sent = match sent {
        Ok(sent) => sent,
        Err(err) => return Some(format!("refused: {err}")),
    };
    let input = sent["body"]["input"].as_array().unwrap();
    let missing = history.iter().find(|item| !input.contains(item))?;
    Some(format!("changed: {missing}"))
}

fn assert_codex_refusal(sent: Result<Value, BuildError>, case: &str, faults: &mut Vec<String>) {
    match sent {
        Ok(sent) => {
            let leaked = sent.to_string().contains("gAAAAA-");
            faults.push(format!(
                "{case}: not refused, ciphertext on the wire: {leaked}"
            ));
        }
        Err(err) => {
            let err = err.to_string();
            assert!(err.contains("start a new conversation"), "{case}: {err}");
            assert!(!err.contains("gAAAAA"), "{case}: {err}");
        }
    }
}

#[test]
fn codex_inseparable_ciphertext_reaches_only_the_account_that_issued_it() {
    use gateway_proto::wire::openai_responses::record_codex_encrypted_content_owner;
    let mut faults = Vec::new();
    for (kind, blob, history) in codex_inseparable_ciphertext("known") {
        record_codex_encrypted_content_owner(&blob, "acct-cipher-a");
        // Official Codex clears the label, not the ciphertext, for a provider not named "OpenAI".
        let mut bare = history.clone();
        bare[0]
            .as_object_mut()
            .unwrap()
            .remove("encrypted_function_args");
        for (label, history) in [("", &history), (", label gone", &bare)] {
            for (session, ctx) in codex_slots("acct-cipher-a", false) {
                if let Some(fault) = codex_replay_fault(history, codex_next_turn(history, &ctx)) {
                    faults.push(format!("{kind}{label}, own account, {session}: {fault}"));
                }
            }
            for (session, ctx) in codex_slots("acct-cipher-b", false) {
                let case = format!("{kind}{label}, other account, {session}");
                assert_codex_refusal(codex_next_turn(history, &ctx), &case, &mut faults);
            }
            // The rebuilt shape has no place for ciphertext other than arguments and compactions.
            for (session, ctx) in codex_slots("acct-cipher-b", true) {
                let case = format!("{kind}{label}, rebuilt, other account, {session}");
                let sent = codex_next_turn(history, &ctx);
                if kind == "argument" {
                    assert_codex_refusal(sent, &case, &mut faults);
                } else if sent.unwrap().to_string().contains(&blob) {
                    faults.push(format!("{case}: ciphertext on the wire"));
                }
            }
        }
    }
    // The rebuilt shape keeps the arguments byte for byte, without the label it never carried.
    let (_, _, history) = codex_inseparable_ciphertext("known").remove(0);
    for (session, ctx) in codex_slots("acct-cipher-a", true) {
        let sent = codex_next_turn_input(&history, &ctx);
        let call = sent.iter().find(|i| i["type"] == "function_call").unwrap();
        assert_eq!(call["arguments"], history[0]["arguments"], "{session}");
        assert!(call.get("encrypted_function_args").is_none(), "{session}");
    }
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// Nobody recorded who issued these, as after a gateway restart.
#[test]
fn codex_inseparable_ciphertext_with_unknown_owner_does_not_follow_a_switch() {
    let mut faults = Vec::new();
    for rebuilt in [false, true] {
        let tag = |session: &str| format!("unknown-{rebuilt}-{}", session.len());
        for (session, ctx) in codex_slots("acct-unknown-b", rebuilt) {
            for (kind, blob, history) in codex_inseparable_ciphertext(&tag(session)) {
                let case = format!("{kind}, rebuilt={rebuilt}, {session}");
                let sent = codex_next_turn(&history, &ctx);
                let refused = ctx.slot_switched || ctx.session_purified;
                if rebuilt && kind != "argument" {
                    if refused && sent.unwrap().to_string().contains(&blob) {
                        faults.push(format!("{case}: ciphertext on the wire"));
                    }
                } else if refused {
                    assert_codex_refusal(sent, &case, &mut faults);
                } else if !rebuilt && let Some(fault) = codex_replay_fault(&history, sent) {
                    faults.push(format!("{case}: {fault}"));
                }
            }
        }
    }
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// The account a session lived on keeps serving it after another one had to turn it down, although
/// a retry counts as a switch and the scheduler marks the session for good. Nobody had recorded the
/// owner before, as after a gateway restart.
#[test]
fn codex_refused_history_continues_on_the_account_it_came_from() {
    for (kind, _, history) in codex_inseparable_ciphertext("recover") {
        let [home, home_retry, home_later] = codex_slots("acct-recover-a", false);
        let others = codex_slots("acct-recover-b", false);
        let before = history.clone();
        let sent = codex_next_turn(&history, &home.1);
        assert_eq!(codex_replay_fault(&history, sent), None, "{kind}");
        for (session, ctx) in &others {
            assert!(codex_next_turn(&history, ctx).is_err(), "{kind}, {session}");
        }
        for (session, ctx) in [home_retry, home_later] {
            let sent = codex_next_turn(&history, &ctx);
            assert_eq!(
                codex_replay_fault(&history, sent),
                None,
                "{kind}, {session}"
            );
        }
        assert_eq!(history, before, "{kind}");
        // Nothing sticks to the account that refused.
        let fresh = [json!({"type": "message", "id": "msg_new", "role": "user",
            "content": [{"type": "input_text", "text": "new conversation"}]})];
        let sent = codex_next_turn(&fresh, &others[1].1);
        assert_eq!(codex_replay_fault(&fresh, sent), None, "{kind}");
    }
}

/// A session that moved is marked for good, and the servers behind a tool issue ciphertext nobody
/// records. Whoever issued the latest item on record was sent everything before it, so the session
/// lives there; with nothing on record there is no telling.
#[test]
fn codex_moved_session_keeps_working_on_its_new_account() {
    use gateway_proto::wire::openai_responses::record_codex_encrypted_content_owner;
    let reasoning = |owner: &str| {
        let blob = format!("gAAAAA-moved-{owner}");
        record_codex_encrypted_content_owner(&blob, owner);
        json!({"type": "reasoning", "id": format!("rs_{owner}"), "encrypted_content": blob,
            "summary": [{"type": "summary_text", "text": "Plan"}]})
    };
    let (old, new) = (reasoning("acct-moved-a"), reasoning("acct-moved-b"));
    let mut faults = Vec::new();
    for (case, recorded, lives_here) in [
        ("moved here", vec![&old, &new], true),
        ("moved away", vec![&new, &old], false),
        ("nothing on record", vec![], false),
    ] {
        for rebuilt in [false, true] {
            for (session, ctx) in codex_slots("acct-moved-b", rebuilt) {
                let tag = format!("moved-{case}-{rebuilt}-{session}");
                for (kind, _, items) in codex_inseparable_ciphertext(&tag) {
                    if rebuilt && kind != "argument" {
                        continue;
                    }
                    let mut history: Vec<Value> = recorded.iter().map(|i| (*i).clone()).collect();
                    history.extend(items.iter().cloned());
                    let case = format!("{kind}, {tag}");
                    let sent = codex_next_turn(&history, &ctx);
                    let unmarked = session == "same session" && recorded.is_empty();
                    if !(unmarked || lives_here && !ctx.slot_switched) {
                        assert_codex_refusal(sent, &case, &mut faults);
                    } else if rebuilt {
                        faults.extend(sent.err().map(|err| format!("{case}: refused: {err}")));
                    } else if let Some(fault) = codex_replay_fault(&items, sent) {
                        faults.push(format!("{case}: {fault}"));
                    }
                }
            }
        }
    }
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// The label of a client is its own claim. It ties that ciphertext to an account, but must not turn
/// the same words elsewhere into ciphertext, and a refusal by the upstream withdraws it.
#[test]
fn codex_ciphertext_claims_stay_within_marked_items() {
    use gateway_proto::wire::openai_responses::mark_codex_encrypted_content_invalid;
    let call = |label: Value| {
        [
            json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "lookup",
            "arguments": r#"{"path":"/srv/shared/readme"}"#, "encrypted_function_args": label}),
        ]
    };
    let [(_, first), ..] = codex_slots("acct-claim-a", false);
    let [(_, second), ..] = codex_slots("acct-claim-b", false);
    assert!(codex_next_turn(&call(json!(["path"])), &first).is_ok());
    assert!(codex_next_turn(&call(json!(["path"])), &second).is_err());
    for label in [json!([]), Value::Null] {
        assert!(codex_next_turn(&call(label), &second).is_ok());
    }

    let compaction =
        [json!({"type": "compaction", "encrypted_content": "gAAAAA-claim-compaction"})];
    assert!(codex_next_turn(&compaction, &first).is_ok());
    assert!(codex_next_turn(&compaction, &second).is_err());
    mark_codex_encrypted_content_invalid("gAAAAA-claim-compaction");
    assert!(codex_next_turn(&compaction, &second).is_ok());
}

/// Which account a request has to go to comes from the gateway's records. The session's last account
/// only counts when there are none, and a history of two accounts names neither.
#[test]
fn codex_ciphertext_names_the_one_account_on_record() {
    use gateway_proto::wire::openai_responses::record_codex_encrypted_content_owner;
    let ask = |items: &[&Value], home: Option<&str>| {
        codex_ciphertext_account(&json!({"input": items}), "", || home.map(Into::into))
    };
    let summary = |blob: &str| json!({"type": "compaction", "encrypted_content": blob});
    let [a, b, new] = ["a", "b", "new"].map(|name| summary(&format!("gAAAAA-named-{name}")));
    record_codex_encrypted_content_owner("gAAAAA-named-a", "acct-a");
    record_codex_encrypted_content_owner("gAAAAA-named-b", "acct-b");
    let plain = json!({"type": "message", "role": "user", "content": "gAAAAA-named-a"});
    assert_eq!(ask(&[&plain], Some("acct-b")), None);
    assert_eq!(
        ask(&[&a, &new], Some("acct-b")),
        Some(Some("acct-a".into()))
    );
    assert_eq!(ask(&[&a, &b], Some("acct-b")), Some(None));
    assert_eq!(ask(&[&new], None), Some(None));
    assert_eq!(ask(&[&new], Some("acct-b")), Some(Some("acct-b".into())));
    // Tied from then on.
    assert_eq!(ask(&[&new], None), Some(Some("acct-b".into())));
}

/// A rebuilt request drops a compaction it may not send, so nothing refuses it: the account it is tied
/// to has to keep getting it, however the session is marked, and no other one ever.
#[test]
fn codex_rebuilt_compactions_stay_with_the_account_they_were_sent_to() {
    let holds = |blob: &str, ctx: &SlotContext| {
        let history = [json!({"type": "compaction", "id": "cmp_1", "encrypted_content": blob})];
        let sent = codex_next_turn(&history, ctx).unwrap().to_string();
        sent.contains(blob)
    };
    let own = codex_slots("acct-rebuilt-a", true);
    let other = codex_slots("acct-rebuilt-b", true);
    // Not sent, not tied: the switched attempt must not take what it dropped.
    assert!(!holds("gAAAAA-rebuilt-1", &other[1].1));
    for (session, ctx) in &own {
        assert!(holds("gAAAAA-rebuilt-1", ctx), "{session}");
    }
    for (session, ctx) in &other {
        assert!(!holds("gAAAAA-rebuilt-1", ctx), "{session}");
    }
}

/// The upstream names no blob when it refuses a history, so every compaction in it gets marked. That
/// says nothing about accounts and must not lock the session out of its own.
#[test]
fn codex_upstream_refusal_does_not_make_a_history_foreign() {
    use gateway_proto::wire::openai_responses::mark_codex_encrypted_content_invalid;
    for (kind, blob, history) in codex_inseparable_ciphertext("refused") {
        mark_codex_encrypted_content_invalid(&blob);
        let sent = codex_next_turn(&history, &codex_slot("acct-refused"));
        assert_eq!(codex_replay_fault(&history, sent), None, "{kind}");
    }
}

/// With the label gone and the owner forgotten, the tool list still says which parameter is sealed:
/// official Codex treats such a call as encrypted unless its label is an empty list.
#[test]
fn codex_declared_encrypted_parameters_do_not_follow_a_switch() {
    let send_message = json!({"type": "function", "name": "send_message", "parameters": {
        "type": "object", "properties": {"target": {"type": "string"},
            "message": {"type": "string", "encrypted": true}}}});
    let namespaced = json!({"type": "namespace", "name": "collaboration", "tools": [send_message]});
    let mut faults = Vec::new();
    for (shape, namespace, tool) in [
        ("namespaced", json!("collaboration"), &namespaced),
        ("flat", Value::Null, &send_message),
    ] {
        for (case, name, param, label, sealed) in [
            ("label gone", "send_message", "message", None, true),
            (
                "plain by label",
                "send_message",
                "message",
                Some(json!([])),
                false,
            ),
            ("other parameter", "send_message", "target", None, false),
            ("other tool", "lookup", "message", None, false),
        ] {
            for rebuilt in [false, true] {
                for (session, ctx) in codex_slots("acct-declared", rebuilt) {
                    let case = format!("{shape}, {case}, rebuilt={rebuilt}, {session}");
                    let arguments = json!({(param): format!("gAAAAA-{case}")}).to_string();
                    let mut call = json!({"type": "function_call", "id": "fc_1",
                        "call_id": "call_1", "name": name, "arguments": arguments});
                    if !namespace.is_null() {
                        call["namespace"] = namespace.clone();
                    }
                    if let Some(label) = &label {
                        call["encrypted_function_args"] = label.clone();
                    }
                    let sent = codex_next_turn_with_tools(&[call], &ctx, json!([tool]));
                    if sealed && (ctx.slot_switched || ctx.session_purified) {
                        assert_codex_refusal(sent, &case, &mut faults);
                        continue;
                    }
                    let sent = sent.unwrap();
                    let input = sent["body"]["input"].as_array().unwrap();
                    let call = input.iter().find(|i| i["type"] == "function_call").unwrap();
                    assert_eq!(call["arguments"], arguments, "{case}");
                }
            }
        }
    }
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// A label that points at nothing leaves ciphertext somewhere in `arguments`, nobody knows where.
#[test]
fn codex_sealed_arguments_that_cannot_be_located_stay_with_their_account() {
    let mut faults = Vec::new();
    for (case, arguments, refused) in [
        (
            "missing parameter",
            r#"{"target":"w","msg":"gAAAAA-lost"}"#,
            true,
        ),
        ("cut short", r#"{"target":"w","message":"gAAAAA-lo"#, true),
        ("not an object", r#"["gAAAAA-lost"]"#, true),
        ("nothing in it", "{}", false),
    ] {
        let history = [
            json!({"type": "function_call", "id": "fc_lost", "call_id": "call_lost",
            "name": "send_message", "arguments": arguments, "encrypted_function_args": ["message"]}),
        ];
        for rebuilt in [false, true] {
            for (session, ctx) in codex_slots("acct-lost", rebuilt) {
                let case = format!("{case}, rebuilt={rebuilt}, {session}");
                let sent = codex_next_turn(&history, &ctx);
                if refused && (ctx.slot_switched || ctx.session_purified) {
                    assert_codex_refusal(sent, &case, &mut faults);
                } else {
                    assert!(sent.is_ok(), "{case}");
                }
            }
        }
    }
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// A label naming the wrong parameter must not hide a value that is on record.
#[test]
fn codex_recorded_argument_is_found_under_a_wrong_label() {
    use gateway_proto::wire::openai_responses::record_codex_encrypted_content_owner;
    record_codex_encrypted_content_owner("gAAAAA-mislabelled", "acct-label-a");
    let history = [
        json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
        "name": "send_message", "arguments": r#"{"msg":"gAAAAA-mislabelled"}"#,
        "encrypted_function_args": ["message"]}),
    ];
    let mut faults = Vec::new();
    for rebuilt in [false, true] {
        for (session, ctx) in codex_slots("acct-label-b", rebuilt) {
            let case = format!("rebuilt={rebuilt}, {session}");
            assert_codex_refusal(codex_next_turn(&history, &ctx), &case, &mut faults);
        }
    }
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// One item another account issued makes the whole history foreign, so an unrecorded one is refused
/// even though nobody marked the session as switched.
#[test]
fn codex_unrecorded_ciphertext_follows_the_rest_of_its_history() {
    use gateway_proto::wire::openai_responses::record_codex_encrypted_content_owner;
    record_codex_encrypted_content_owner("gAAAAA-rest-known", "acct-rest-a");
    let reasoning = json!({"type": "reasoning", "id": "rs_rest", "encrypted_content": "gAAAAA-rest-known",
        "summary": [{"type": "summary_text", "text": "Plan"}]});
    let mut faults = Vec::new();
    for rebuilt in [false, true] {
        for (kind, _, items) in codex_inseparable_ciphertext(&format!("rest-{rebuilt}")) {
            if rebuilt && kind != "argument" {
                continue;
            }
            let mut history = vec![reasoning.clone()];
            history.extend(items);
            let mut ctx = codex_slot("acct-rest-b");
            ctx.redaction_enabled = rebuilt;
            let case = format!("{kind}, rebuilt={rebuilt}");
            assert_codex_refusal(codex_next_turn(&history, &ctx), &case, &mut faults);
            ctx.account_id = "acct-rest-a".into();
            assert!(codex_next_turn(&history, &ctx).is_ok(), "{case}");
        }
    }
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// A summary this gateway wrote itself is readable text under a prefix of its own.
#[test]
fn codex_summaries_written_by_the_gateway_are_no_ciphertext() {
    use gateway_proto::wire::openai_responses::encode_compaction_summary;
    let history = [json!({"type": "compaction", "id": "cmp_own",
        "encrypted_content": encode_compaction_summary("Checkpoint")})];
    for (session, mut ctx) in codex_slots("acct-own-summary", false) {
        // An account each, so none of them passes on what an earlier one was sent.
        ctx.account_id = format!("acct-own-summary, {session}").into();
        let sent = codex_next_turn(&history, &ctx);
        assert_eq!(codex_replay_fault(&history, sent), None, "{session}");
    }
}

/// Items with an `encrypted_content` of their own, which official Codex itself leaves out at times.
fn codex_separable_ciphertext(tag: &str) -> Vec<Value> {
    let mut items = codex_replay_items(tag);
    items.retain(|item| item["type"] != "reasoning" && item.get("encrypted_content").is_some());
    for item in &mut items {
        let item = item.as_object_mut().unwrap();
        if item.remove("encrypted_function_args").is_some() {
            item.insert("arguments".to_owned(), json!("{\"q\": 1}"));
        }
    }
    items.extend([
        json!({"type": "web_search_call", "id": "ws_1", "status": "completed",
            "action": {"type": "search", "query": "weather"}, "encrypted_content": format!("gAAAAA-{tag}-search")}),
        json!({"type": "tool_search_call", "id": "ts_1", "call_id": "call_ts", "status": "completed",
            "execution": "server", "arguments": {}, "encrypted_content": format!("gAAAAA-{tag}-tools")}),
        json!({"type": "image_generation_call", "id": "ig_1", "status": "completed", "result": "aGk=",
            "encrypted_content": format!("gAAAAA-{tag}-image")}),
        json!({"type": "local_shell_call", "id": "ls_1", "call_id": "call_ls", "status": "completed",
            "action": {"type": "exec", "command": ["ls"]}, "encrypted_content": format!("gAAAAA-{tag}-shell")}),
    ]);
    items
}

#[test]
fn codex_separable_ciphertext_is_all_a_foreign_account_misses() {
    let mut faults = Vec::new();
    for (owner, tag) in [("recorded", "sep-known"), ("unknown", "sep-unknown")] {
        let items = codex_separable_ciphertext(tag);
        assert_eq!(items.len(), 7);
        if owner == "recorded" {
            // Seen on their way out, so the decoder has to have noted who issued them.
            let mut decoder = ResponsesUpstreamEventDecoder::for_codex("acct-sep-a");
            for (index, item) in items.iter().enumerate() {
                let done = json!({"type": "response.output_item.done", "output_index": index, "item": item});
                decoder
                    .decode_chunk(None, &done.to_string(), &mut Vec::new())
                    .unwrap();
            }
        }
        let bare: Vec<Value> = items
            .iter()
            .map(|item| {
                let mut item = item.clone();
                item.as_object_mut().unwrap().remove("encrypted_content");
                item
            })
            .collect();
        for (account, session, ctx) in ["acct-sep-a", "acct-sep-b"]
            .into_iter()
            .flat_map(|account| codex_slots(account, false).map(|(case, ctx)| (account, case, ctx)))
        {
            let kept = match owner {
                "recorded" => account == "acct-sep-a",
                _ => session == "same session",
            };
            // One at a time: no neighbour gives the history away.
            for (item, bare) in items.iter().zip(&bare) {
                let sent = codex_next_turn_input(std::slice::from_ref(item), &ctx);
                if !sent.contains(if kept { item } else { bare }) {
                    let id = &item["id"];
                    faults.push(format!(
                        "{owner}, {account}, {session}: {id}: kept={kept} but sent {sent:?}"
                    ));
                }
            }
        }
    }
    // A sealed message without text has nothing left to send.
    let mut empty = json!({"type": "message", "id": "msg_empty", "role": "assistant",
        "content": [], "encrypted_content": "gAAAAA-unknown-empty"});
    let [_, (_, switched), _] = codex_slots("acct-sep-b", false);
    let sent = codex_next_turn_input(std::slice::from_ref(&empty), &switched);
    assert!(sent.iter().all(|item| item["id"] != "msg_empty"));
    empty["content"] = json!([{"type": "output_text", "text": "kept"}]);
    let sent = codex_next_turn_input(std::slice::from_ref(&empty), &switched);
    assert!(sent.iter().any(|item| item["id"] == "msg_empty"));
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// A finished turn as the client replays it: the account it came from gets every field back, another
/// one gets nothing at all while a sealed argument is in it.
#[test]
fn codex_finished_turn_returns_whole_or_not_at_all() {
    let items = codex_replay_items("owner");
    let client = codex_responses_client_frames("acct-owner", &codex_turn_frames(&items, json!([])));
    let mut history = codex_client_history(&client);
    for (session, ctx) in codex_slots("acct-owner", false) {
        let sent = codex_next_turn_input(&history, &ctx);
        assert_codex_history_matches(&items, &sent, session);
    }
    for (session, ctx) in codex_slots("acct-other", false) {
        assert!(codex_next_turn(&history, &ctx).is_err(), "{session}");
    }
    history.retain(|item| item["id"] != "fc_sealed_args");
    for (session, ctx) in codex_slots("acct-other", false) {
        let sent = codex_next_turn_input(&history, &ctx);
        assert!(!json!(sent).to_string().contains("gAAAAA-"), "{session}");
        let find = |id: &str| sent.iter().find(|item| item["id"] == id).unwrap();
        // An empty list seals nothing; it only says the message was sent in the clear.
        assert_eq!(find("fc_plain_args")["encrypted_function_args"], json!([]));
        assert_eq!(find("msg_parts")["content"], history[1]["content"]);
        for call in ["call_2", "call_3", "call_4"] {
            let kinds = sent.iter().filter(|item| item["call_id"] == call).count();
            assert_eq!(kinds, 2, "{call}");
        }
    }
}

#[test]
fn codex_item_fidelity_leaves_other_client_protocols_unchanged() {
    use gateway_proto::wire::ClientStreamEncoder;
    use gateway_proto::wire::anthropic::AnthropicStreamEncoder;
    use gateway_proto::wire::gemini::GeminiStreamEncoder;
    use gateway_proto::wire::openai_chat::OpenAiChatStreamEncoder;

    let items = codex_replay_items("protocols");
    let mut frames = codex_turn_frames(&items, json!(items));
    overlap_codex_calls(&mut frames);

    // `new()` is the API-direct decoder, which this path never touches.
    let run = |mut decoder: ResponsesUpstreamEventDecoder,
               encoder: &mut dyn ClientStreamEncoder|
     -> Vec<Vec<Value>> {
        frames
            .iter()
            .map(|frame| {
                let mut events = Vec::new();
                decoder
                    .decode_chunk(frame["type"].as_str(), &frame.to_string(), &mut events)
                    .unwrap();
                let mut sse = bytes::BytesMut::new();
                for event in events {
                    encoder.encode(event, &mut sse).unwrap();
                }
                std::str::from_utf8(&sse)
                    .unwrap()
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                    .map(|mut value| {
                        value.as_object_mut().unwrap().remove("created");
                        value
                    })
                    .collect()
            })
            .collect()
    };
    let encoders: [fn() -> Box<dyn ClientStreamEncoder>; 3] = [
        || Box::new(OpenAiChatStreamEncoder::new()),
        || Box::new(AnthropicStreamEncoder::new()),
        || Box::new(GeminiStreamEncoder::new(true)),
    ];
    for make in encoders {
        let codex = run(
            ResponsesUpstreamEventDecoder::for_codex("acct-protocols"),
            make().as_mut(),
        );
        let direct = run(ResponsesUpstreamEventDecoder::new(), make().as_mut());
        assert!(codex.iter().flatten().count() > items.len());
        assert_eq!(codex, direct);
    }

    // The API-direct decoder hands no original to the Responses encoder either.
    let mut direct = ResponsesUpstreamEventDecoder::new().with_account_id("acct-protocols");
    let mut events = Vec::new();
    for frame in &frames {
        direct
            .decode_chunk(frame["type"].as_str(), &frame.to_string(), &mut events)
            .unwrap();
    }
    assert!(!events.iter().any(|event| matches!(
        event,
        FlatStreamEvent::ItemMeta {
            upstream_item: Some(_),
            ..
        }
    )));
}

#[test]
fn responses_local_tool_callbacks_promote_stop_reason_to_tool_use_unless_answered() {
    for (call_type, out_type, payload_field) in [
        (
            "shell_call",
            "shell_call_output",
            json!({"action": {"commands": ["ls"]}}),
        ),
        (
            "local_shell_call",
            "local_shell_call_output",
            json!({"action": {"type": "exec", "command": ["ls"]}}),
        ),
        (
            "apply_patch_call",
            "apply_patch_call_output",
            json!({"operation": {"type": "update_file", "path": "a.rs", "diff": "+x"}}),
        ),
    ] {
        let mut call_item = json!({
            "type": call_type,
            "id": "item_1",
            "call_id": "call_local_1",
            "status": "completed",
        });
        for (k, v) in payload_field.as_object().unwrap() {
            call_item[k] = v.clone();
        }
        let completed = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_local_cb",
                "status": "completed",
                "model": "gpt-5.4",
                "output": [call_item]
            }
        });
        let mut dec = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        dec.decode_json_events(&completed, &mut events).unwrap();
        let mut col = FlatResultCollector::new();
        col.extend_events(events);
        let collected = col.finish().unwrap();
        assert_eq!(
            collected.stop_reason,
            FlatStopReason::ToolUse,
            "unanswered {call_type} must promote stop_reason to ToolUse"
        );

        // When paired with its matching `*_output` in the same response, stop_reason stays EndTurn.
        let mut paired = completed.clone();
        paired["response"]["output"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "type": out_type,
                "id": "out_1",
                "call_id": "call_local_1",
                "status": "completed",
                "output": "ok"
            }));
        let mut dec2 = ResponsesUpstreamEventDecoder::new();
        let mut events2 = Vec::new();
        dec2.decode_json_events(&paired, &mut events2).unwrap();
        let mut col2 = FlatResultCollector::new();
        col2.extend_events(events2);
        let collected2 = col2.finish().unwrap();
        assert_eq!(
            collected2.stop_reason,
            FlatStopReason::EndTurn,
            "answered {call_type} + {out_type} must remain EndTurn"
        );
    }

    // Terminal `response.completed` replay must neither repeat nor replace an already-finished
    // local_shell_call callback item.
    let orig = json!({
        "type": "local_shell_call",
        "id": "lsh_orig",
        "call_id": "call_sh_orig",
        "status": "completed",
        "action": {"type": "exec", "command": ["ls"]},
        "encrypted_content": "gAAAAA-original"
    });
    let mut mutated = orig.clone();
    mutated["encrypted_content"] = json!("gAAAAA-terminal-differs");
    let frames = vec![
        json!({"type": "response.created", "response": {"id": "resp_lsh", "model": "gpt-5.4"}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": orig}),
        json!({"type": "response.completed", "response": {
            "id": "resp_lsh",
            "status": "completed",
            "output": [mutated]
        }}),
    ];
    let client = codex_responses_client_frames("acct-lsh-replay", &frames);
    let done_items: Vec<Value> = client
        .into_iter()
        .flatten()
        .filter(|f| f["type"] == "response.output_item.done")
        .map(|f| f["item"].clone())
        .collect();
    assert_eq!(done_items, vec![orig]);
}

#[test]
fn codex_decoder_records_nested_encrypted_content_parts_owner() {
    use gateway_proto::wire::openai_responses::codex_encrypted_content_owner;

    let agent_blob = "gAAAAA-decoder-nested-agent-msg-a";
    let output_blob = "gAAAAA-decoder-nested-tool-output-a";
    let agent_item = json!({
        "type": "agent_message",
        "id": "am_nested_1",
        "author": "/root",
        "recipient": "/root/w",
        "content": [
            {"type": "input_text", "text": "Payload:\n"},
            {"type": "encrypted_content", "encrypted_content": agent_blob}
        ]
    });
    let output_item = json!({
        "type": "function_call_output",
        "id": "fco_nested_1",
        "call_id": "call_nested_1",
        "output": [
            {"type": "input_text", "text": "visible"},
            {"type": "encrypted_content", "encrypted_content": output_blob}
        ]
    });
    let mut dec = ResponsesUpstreamEventDecoder::for_codex("acct-nested-a");
    let mut events = Vec::new();
    for (idx, item) in [&agent_item, &output_item].into_iter().enumerate() {
        let frame = json!({
            "type": "response.output_item.done",
            "output_index": idx,
            "item": item,
        });
        dec.decode_chunk(
            Some("response.output_item.done"),
            &frame.to_string(),
            &mut events,
        )
        .unwrap();
    }

    assert_eq!(
        codex_encrypted_content_owner(agent_blob).as_deref(),
        Some("acct-nested-a")
    );
    assert_eq!(
        codex_encrypted_content_owner(output_blob).as_deref(),
        Some("acct-nested-a")
    );

    let history = [agent_item, output_item];
    let mut own_switched = codex_slot("acct-nested-a");
    own_switched.slot_switched = true;
    own_switched.session_purified = true;
    assert!(
        codex_next_turn(&history, &own_switched).is_ok(),
        "issuing account must still accept its own nested encrypted_content parts"
    );

    let other = codex_slot("acct-nested-b");
    let err = codex_next_turn(&history, &other).unwrap_err().to_string();
    assert!(err.contains("start a new conversation"), "{err}");
}
