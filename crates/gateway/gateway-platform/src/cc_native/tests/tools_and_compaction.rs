use super::super::headers::{
    BETA_ADVISOR_TOOL, BETA_COMPACT_20260112, BETA_CONTEXT_MGMT, BETA_DANGEROUS_TOOL_USE,
    BETA_EXTENDED_CACHE_TTL, BETA_FALLBACK_CREDIT, BETA_SERVER_SIDE_FALLBACK, BETA_TASK_BUDGETS,
};
use super::super::{CcNativeBuildOptions, CcNativeBuilder, ClaudeUpstreamEventDecoder};
use crate::{PlatformBuilder, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CacheTtl, ClientOrigin, FlatBlock, FlatItem, FlatMedia, FlatResultCollector,
    FlatRole, FlatStopReason, FlatStreamEvent, FlatToolDef, MediaKind, MediaSource,
    NormalizedFlatRequest, OfficialCcOriginTier, RoutingFacts, SealedBlob, SlotContext,
    TargetChannel, ThinkingMode, VendorProto, WireProtocol,
};
use http::HeaderMap;
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn compaction_subagent_and_advisor_end_to_end_cc_native() {
    // 1. Outbound: opaque compaction/advisor replay, history-only advisor beta,
    //    advisor `input_schema` strip, and subagent header + `cc_is_subagent=true` propagation.
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "delegate check"));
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
                    "content": "Prior conversation compacted cleanly."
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
                    "id": "srvtoolu_adv_1",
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
                    "tool_use_id": "srvtoolu_adv_1",
                    "content": {"type": "advisor_result", "text": "Use async lock."}
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem::user_text(2, "Proceed."));
    // Advisor tool with stray `input_schema` -> MUST be stripped on wire!
    let mut adv_tool =
        FlatToolDef::function("advisor", None, json!({"type": "object", "properties": {}}));
    adv_tool.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    adv_tool.raw_server_spec = Some(json!({
        "type": "advisor_20260301",
        "name": "advisor",
        "model": "claude-opus-4-6",
        "input_schema": {"type": "object"}
    }));
    req.tools.push(adv_tool);
    req.passthrough.extra_fields.insert(
        "inbound_cc_1p_request_class".to_owned(),
        json!("blocking-subagent"),
    );
    req.passthrough
        .extra_fields
        .insert("inbound_cc_request_class".to_owned(), json!("subagent"));
    req.passthrough
        .extra_fields
        .insert("inbound_cc_agent_id".to_owned(), json!("agent-123"));
    req.passthrough
        .extra_fields
        .insert("inbound_cc_is_subagent".to_owned(), json!(true));
    req.after_parse();

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-sub");
    let draft_sub = AttemptDraft::from_shared(Arc::new(req));
    assert!(
        CcNativeBuilder
            .fill(&draft_sub, &ctx)
            .unwrap()
            .payload
            .system
            .is_none()
    );
    let out = CcNativeBuilder
        .fill_with_options(
            &draft_sub,
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                ..Default::default()
            },
        )
        .unwrap();

    // Opaque compaction + advisor blocks replayed verbatim!
    let asst_blocks = out.payload.messages[1]["content"].as_array().unwrap();
    assert_eq!(asst_blocks[0]["type"], "compaction");
    assert_eq!(asst_blocks[1]["type"], "server_tool_use");
    assert_eq!(asst_blocks[2]["type"], "advisor_tool_result");
    // Advisor tool has `type: advisor_20260301`, `model`, and NO stray `input_schema`!
    let wire_adv = &out.payload.tools.as_ref().unwrap()[0];
    assert_eq!(wire_adv["type"], "advisor_20260301");
    assert!(wire_adv.get("input_schema").is_none());
    // Stage 3 CRAG wire parity: cut ALL caller subagent headers & billing `cc_is_subagent=true`
    // leaks on managed CRAG/SHM slots; normal/custom subagent turns emit `main`/`main`!
    assert_eq!(
        out.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    assert_eq!(
        out.headers.get("x-claude-code-request-class").unwrap(),
        "main"
    );
    assert!(out.headers.get("x-claude-code-agent-id").is_none());
    assert!(
        out.headers.get("x-claude-code-parent-session-id").is_none(),
        "dead 2.1.337 header x-claude-code-parent-session-id must not be emitted"
    );
    assert!(
        !out.payload.system.as_ref().unwrap()[0]["text"]
            .as_str()
            .unwrap()
            .contains("cc_is_subagent=true;")
    );
    // History-only advisor turn ALSO triggers `advisor-tool-2026-03-01` beta even without tool in `tools[]`.
    let mut req_hist_only = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_hist_only.items.push(FlatItem::user_text(0, "hi"));
    req_hist_only.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({"type": "advisor_redacted_result", "tool_use_id": "srvtoolu_1", "content": "enc"}),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_hist_only.items.push(FlatItem::user_text(2, "next"));
    let out_hist = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_hist_only)), &ctx)
        .unwrap();
    assert!(
        out_hist
            .headers
            .get("anthropic-beta")
            .unwrap()
            .to_str()
            .unwrap()
            .contains(BETA_ADVISOR_TOOL)
    );

    // 2. Inbound SSE decoder: compaction + compaction_delta + server_tool_use + advisor_tool_result
    //    + stop_reason="compaction" + usage.iterations!
    let mut dec = ClaudeUpstreamEventDecoder::with_account_id("acct-adv");
    let mut evs = Vec::new();
    dec.decode_chunk(
        Some("message_start"),
        r#"{"type":"message_start","message":{"id":"msg_adv","role":"assistant","model":"claude-sonnet-5-5","content":[],"usage":{"input_tokens":50,"output_tokens":1}}}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_start"),
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":""}}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_delta"),
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"Summary chunk.","encrypted_content":"enc_cmp_01"}}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_stop"),
        r#"{"type":"content_block_stop","index":0}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_start"),
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_01","name":"advisor","input":{}}}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_delta"),
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"check\"}"}}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_stop"),
        r#"{"type":"content_block_stop","index":1}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_start"),
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"advisor_tool_result","tool_use_id":"srvtoolu_01","content":{"type":"advisor_result","text":"Looks safe."}}}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_stop"),
        r#"{"type":"content_block_stop","index":2}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("message_delta"),
        r#"{"type":"message_delta","delta":{"stop_reason":"compaction"},"usage":{"output_tokens":30,"iterations":[{"type":"advisor_message","model":"claude-opus-4-6","input_tokens":100,"output_tokens":20}]}}"#,
        &mut evs,
    )
    .unwrap();
    dec.decode_chunk(Some("message_stop"), r#"{"type":"message_stop"}"#, &mut evs)
        .unwrap();
    dec.finish(&mut evs).unwrap();

    // `server_tool_use` MUST NEVER emit `ToolCallStart`!
    assert!(
        !evs.iter()
            .any(|e| matches!(e, FlatStreamEvent::ToolCallStart { .. }))
    );
    let iters = dec
        .usage_iterations()
        .expect("usage.iterations must be captured");
    assert_eq!(iters.len(), 1);
    assert_eq!(iters[0]["type"], "advisor_message");

    let mut collector = FlatResultCollector::new();
    collector.extend_events(evs);
    let collected = collector.finish().unwrap();
    assert_eq!(
        collected.stop_reason,
        FlatStopReason::Other(CompactString::const_new("compaction"))
    );
    assert_eq!(collected.blocks.len(), 3);
}

pub(super) fn cc_native_adds_inline_tools_beta_for_inline_definitions() {
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    const INLINE_BETA: &str = "inline-tools-2026-09-15";
    let definition = json!({
        "type": "tool_definition",
        "definition": {"name": "Lookup", "input_schema": {"type": "object"}}
    });
    let reference = json!({"type": "tool_reference", "tool_name": "Lookup"});
    for (tool, inbound, rejected, expected) in [
        (&definition, true, false, 1),
        (&definition, false, false, 1),
        (&reference, false, false, 0),
        (&definition, true, true, 0),
    ] {
        let tools = if tool == &reference {
            json!([definition["definition"]])
        } else {
            json!([])
        };
        let raw = serde_json::to_vec(&json!({
            "model": "claude-fable-5-2",
            "max_tokens": 1024,
            "tools": tools,
            "messages": [
                {"role": "user", "content": "Look this up"},
                {"role": "system", "content": [{"type": "tool_addition", "tool": tool}]},
                {"role": "assistant", "content": "I can use Lookup."},
                {"role": "user", "content": "Use Lookup"}
            ]
        }))
        .unwrap();
        let mut headers = HeaderMap::new();
        if inbound {
            headers.insert("anthropic-beta", INLINE_BETA.parse().unwrap());
        }
        let request = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-inline-tools");
        if rejected {
            ctx.sticky_rejected_betas.push(INLINE_BETA.to_owned());
        }
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(request)), &ctx)
            .unwrap();
        assert!(out.payload.messages.iter().any(|message| {
            message["role"] == "system"
                && message["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        block["type"] == "tool_addition" && block["tool"]["type"] == tool["type"]
                    })
                })
        }));
        let betas = out.headers["anthropic-beta"].to_str().unwrap();
        assert_eq!(
            betas.split(',').filter(|beta| *beta == INLINE_BETA).count(),
            expected
        );
    }

    // Both feature declarations must come from the retained inline definition alone.
    let raw = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5", "stream": true, "max_tokens": 1024, "tools": [],
        "messages": [
            {"role": "user", "content": "Previous conversation summary"},
            {"role": "assistant", "content": "Acknowledged"},
            {"role": "user", "content": "Check notes"},
            {"role": "system", "content": [
                {"type": "text", "text": "A tool was added."},
                {"type": "tool_addition", "tool": {"type": "tool_definition", "definition": {
                    "name": "Lookup", "input_schema": {"type": "object"}, "strict": true,
                    "defer_loading": true, "input_examples": [{}]
                }}}
            ]},
            {"role": "assistant", "content": "Ready"},
            {"role": "user", "content": "Continue"}
        ]
    }))
    .unwrap();
    let request = AnthropicWireParser
        .parse_normalized(&raw, &HeaderMap::new())
        .unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(request));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-inline-tools");
    let advanced = "advanced-tool-use-2025-11-20";
    let structured = "structured-outputs-2025-12-15";
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();
    let betas: Vec<_> = out.headers["anthropic-beta"]
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(betas.iter().filter(|&&b| b == advanced).count(), 1);
    assert!(
        betas
            .windows(2)
            .any(|w| w == [advanced, "mid-conversation-system-clear-at-2026-08-21"])
    );
    assert!(betas.ends_with(&[structured, INLINE_BETA]));
    let history = &out.payload.messages[3];
    assert_eq!(history["role"], "system");
    assert_eq!(history["content"][0]["type"], "text");
    assert_eq!(history["content"][1]["tool"]["definition"]["strict"], true);

    ctx.sticky_rejected_betas = vec![structured.to_owned(), advanced.to_owned()];
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();
    let betas = out.headers["anthropic-beta"].to_str().unwrap();
    assert!(!betas.contains(structured) && !betas.contains(advanced));
    let def = &out.payload.messages[3]["content"][1]["tool"]["definition"];
    assert!(def.is_object());
    for field in ["strict", "defer_loading", "input_examples"] {
        assert!(def.get(field).is_none());
    }

    let direct = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "ep-inline",
    );
    let out = crate::api_direct::AnthropicApiDirectBuilder::default()
        .fill(&draft, &direct)
        .unwrap();
    let betas = out.headers["anthropic-beta"].to_str().unwrap();
    assert_eq!(betas, [structured, advanced, INLINE_BETA].join(","));

    // Responses clients explicitly send the default even when structured output is disabled.
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-responses");
    for strict in [false, true] {
        let raw = serde_json::to_vec(&json!({
            "model": "claude-opus-5-5", "input": "Look up notes",
            "tools": [{"type": "function", "name": "lookup", "strict": strict,
                "parameters": {"type": "object", "properties": {}}}]
        }))
        .unwrap();
        let request = OpenAiResponsesWireParser
            .parse_normalized(&raw, &HeaderMap::new())
            .unwrap();
        assert_eq!(request.tools[0].strict, Some(strict));
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(request)), &ctx)
            .unwrap();
        let tool = &out.payload.tools.as_ref().unwrap()[0];
        assert_eq!(tool.get("strict"), strict.then_some(&Value::Bool(true)));
        assert_eq!(
            out.headers["anthropic-beta"]
                .to_str()
                .unwrap()
                .contains(structured),
            strict
        );
    }
}

pub(super) fn cc_native_roundtrips_inline_tool_addition_and_tool_removal_wire_schema() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let raw = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "tools": [
            {"type": "advisor_20260301", "name": "advisor", "model": "claude-opus-5-5"},
            {
                "name": "mcp__docs__search",
                "description": "Search docs",
                "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
            }
        ],
        "messages": [
            {"role": "user", "content": "Start investigation"},
            {"role": "assistant", "content": "Ready to investigate."},
            {"role": "user", "content": "Investigate issue"},
            {
                "role": "system",
                "content": [
                    {"type": "text", "text": "Updating available tools for this turn."},
                    {
                        "type": "tool_addition",
                        "tool": {"type": "tool_reference", "name": "mcp__docs__search"}
                    },
                    {
                        "type": "tool_addition",
                        "tool": {
                            "type": "tool_definition",
                            "definition": {
                                "name": "mcp__inline__lookup",
                                "description": "Inline lookup",
                                "input_schema": {"type": "object"}
                            }
                        },
                        "cache_control": {"type": "ephemeral", "ttl": "1h"}
                    },
                    {
                        "type": "tool_removal",
                        "tool": {"type": "tool_reference", "name": "advisor"},
                        "cache_control": {"type": "ephemeral", "ttl": "5m"}
                    }
                ]
            },
            {"role": "assistant", "content": "Got it, continuing without advisor."},
            {"role": "user", "content": "Now drop the MCP search tool too."},
            {
                "role": "system",
                "content": [
                    {"type": "text", "text": "Tool set narrowed at end of turn."},
                    {
                        "type": "tool_removal",
                        "tool": {"type": "tool_reference", "name": "mcp__docs__search"},
                        "cache_control": {"type": "ephemeral", "ttl": "5m"}
                    },
                    {
                        "type": "tool_removal",
                        "tool": {"type": "tool_reference", "name": ""}
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let headers = HeaderMap::new();
    let request = AnthropicWireParser
        .parse_normalized(&raw, &headers)
        .unwrap();
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-tool-removal-rt");
    ctx.persona_preset = Some(CompactString::const_new("custom"));
    let out = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(request)), &ctx)
        .unwrap();

    // Every non-directive `role: "system"` message must precede an `assistant` message or end the array.
    for (i, msg) in out.payload.messages.iter().enumerate() {
        if msg["role"] == "system" && msg["content"].as_array().is_some_and(|arr| !arr.is_empty()) {
            let next_role = out
                .payload
                .messages
                .get(i + 1)
                .and_then(|m| m["role"].as_str());
            assert!(
                matches!(next_role, None | Some("assistant")),
                "non-empty role=system at index {i} must precede assistant or end array, next={next_role:?}: {:?}",
                out.payload.messages
            );
        }
    }

    // Mid-conversation `role: "system"` turn (preceding `assistant`, matching PH24 `messages[19]`):
    // preserves text + tool_addition (tool_reference & tool_definition) + tool_removal (advisor).
    let mid_sys = &out.payload.messages[3];
    assert_eq!(mid_sys["role"], "system");
    assert_eq!(out.payload.messages[4]["role"], "assistant");
    let mid_blocks = mid_sys["content"].as_array().unwrap();
    assert_eq!(
        mid_blocks.len(),
        4,
        "expected text + 2 additions + 1 removal: {mid_blocks:?}"
    );
    assert_eq!(mid_blocks[0]["type"], "text");
    assert_eq!(mid_blocks[1]["type"], "tool_addition");
    assert_eq!(mid_blocks[1]["tool"]["type"], "tool_reference");
    assert_eq!(mid_blocks[1]["tool"]["name"], "mcp__docs__search");
    assert!(mid_blocks[1]["tool"].get("tool_name").is_none());

    assert_eq!(mid_blocks[2]["type"], "tool_addition");
    assert_eq!(mid_blocks[2]["tool"]["type"], "tool_definition");
    assert_eq!(
        mid_blocks[2]["tool"]["definition"]["name"],
        "mcp__inline__lookup"
    );
    assert_eq!(mid_blocks[2]["cache_control"]["type"], "ephemeral");
    assert_eq!(mid_blocks[2]["cache_control"]["ttl"], "1h");

    let advisor_removal = &mid_blocks[3];
    assert_eq!(advisor_removal["type"], "tool_removal");
    assert_eq!(advisor_removal["tool"]["type"], "tool_reference");
    assert_eq!(advisor_removal["tool"]["name"], "advisor");
    assert!(
        advisor_removal.get("tool_name").is_none(),
        "tool_removal must never emit illegal top-level tool_name: {advisor_removal:?}"
    );
    assert_eq!(advisor_removal["cache_control"]["type"], "ephemeral");
    assert_eq!(advisor_removal["cache_control"]["ttl"], "5m");

    // Trailing `role: "system"` turn (end of messages array):
    // preserves text + MCP tool_removal (with cache_control), and skips empty tool_removal.
    let tail_sys = out.payload.messages.last().unwrap();
    assert_eq!(tail_sys["role"], "system");
    let tail_blocks = tail_sys["content"].as_array().unwrap();
    assert_eq!(
        tail_blocks.len(),
        2,
        "empty tool_removal must be omitted: {tail_blocks:?}"
    );
    assert_eq!(tail_blocks[0]["type"], "text");
    let mcp_removal = &tail_blocks[1];
    assert_eq!(mcp_removal["type"], "tool_removal");
    assert_eq!(mcp_removal["tool"]["type"], "tool_reference");
    assert_eq!(mcp_removal["tool"]["name"], "mcp__docs__search");
    assert!(mcp_removal.get("tool_name").is_none());
    assert_eq!(mcp_removal["cache_control"]["type"], "ephemeral");
}

pub(super) fn cc_native_does_not_emit_illegal_system_tool_removal_between_user_messages() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let raw = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "tools": [
            {"type": "advisor_20260301", "name": "advisor", "model": "claude-opus-5-5"}
        ],
        "messages": [
            {"role": "user", "content": "First user message"},
            {
                "role": "system",
                "content": [
                    {
                        "type": "tool_removal",
                        "tool": {"type": "tool_reference", "name": "advisor"},
                        "cache_control": {"type": "ephemeral", "ttl": "1h"}
                    }
                ]
            },
            {"role": "user", "content": "Second user message"}
        ]
    }))
    .unwrap();

    let request = AnthropicWireParser
        .parse_normalized(&raw, &HeaderMap::new())
        .unwrap();
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-tool-removal-sandwich");
    let out = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(request)), &ctx)
        .unwrap();

    assert!(
        out.payload.messages.iter().all(|m| m["role"] != "system"),
        "must not emit role=system between two user turns: {:?}",
        out.payload.messages
    );
    assert!(
        out.payload.messages.iter().any(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b.get("cache_control").is_some()))
        }),
        "carried cache_control from dropped tool_removal must survive on preceding user turn: {:?}",
        out.payload.messages
    );
}

pub(super) fn cc_native_preserves_anthropic_opaque_compact_beta_text_docs_and_request_classes() {
    // Bug #1 + Bug #2 + Bug #3 + Bug #4 comprehensive positive & negative coverage.
    let mut facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-5-5", true);
    facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialDirect,
        version: Some(CompactString::const_new("2.1.337")),
    };
    let mut req = NormalizedFlatRequest::new(facts);
    req.passthrough.anthropic_context_management = Some(json!({
        "edits": [
            { "type": "compact_20260112", "trigger": { "type": "input_tokens", "value": 150000 } },
            { "type": "clear_thinking_20251015", "keep": { "type": "thinking_turns", "value": 1 } }
        ]
    }));
    req.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!([
            "context-management-2025-06-27",
            "compact-2026-01-12",
            "compact-2026-01-12"
        ]),
    );
    req.passthrough
        .extra_fields
        .insert("inbound_cc_request_class".to_owned(), json!("subagent"));
    req.passthrough.extra_fields.insert(
        "inbound_cc_1p_request_class".to_owned(),
        json!("blocking-subagent"),
    );
    req.items
        .push(FlatItem::user_text(0, "Review these files."));
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Document,
            media_type: CompactString::const_new("text/plain"),
            source: MediaSource::Text {
                data: "E2E plain text document payload 7788\nline 2\n".to_owned(),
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
        cache_ttl: Some(CacheTtl::FiveMin),
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Document,
            media_type: CompactString::const_new("application/pdf"),
            source: MediaSource::Base64 {
                data: "JVBERi0xLjQK".to_owned(),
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
                    "content": "COMPACTION_SUMMARY_TOKEN_98765"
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
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_1",
                    "name": "web_search",
                    "input": { "query": "rust" },
                    "cache_control": { "type": "ephemeral", "ttl": "1h", "scope": "global" }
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
    req.items.push(FlatItem::assistant_text(1, "Summarized."));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_read_1".to_owned(),
            name: "Read".to_owned(),
            args_json: r#"{"file_path":"notes.txt"}"#.to_owned(),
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
            call_id: "toolu_read_1".to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "read ok".to_owned(),
            attachments: vec![FlatMedia {
                kind: MediaKind::Document,
                media_type: CompactString::const_new("text/plain"),
                source: MediaSource::Text {
                    data: "tool_result plain text doc".to_owned(),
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
    req.after_parse();

    let shared = Arc::new(req);
    let draft = AttemptDraft::from_shared(Arc::clone(&shared));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    ctx.official_passthrough = true;
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();

    // Bug #1: Anthropic `compaction` & `server_tool_use` survive; foreign OpenAiResponses opaque dropped; `scope: global` stripped.
    let asst_blocks = out.payload.messages[1]["content"].as_array().unwrap();
    assert!(asst_blocks.iter().any(|b| {
        b["type"] == "compaction" && b["content"] == "COMPACTION_SUMMARY_TOKEN_98765"
    }));
    let srv_block = asst_blocks
        .iter()
        .find(|b| b["type"] == "server_tool_use")
        .expect("server_tool_use preserved");
    assert!(srv_block["cache_control"].get("scope").is_none());
    assert!(
        !asst_blocks
            .iter()
            .any(|b| b.get("encrypted_content").is_some())
    );

    // Bug #2: `compact-2026-01-12` present exactly once right after `context-management-2025-06-27`.
    let betas: Vec<&str> = out
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    let cm_pos = betas
        .iter()
        .position(|&b| b == BETA_CONTEXT_MGMT)
        .expect("context-management beta");
    let compact_positions: Vec<usize> = betas
        .iter()
        .enumerate()
        .filter_map(|(i, &b)| (b == BETA_COMPACT_20260112).then_some(i))
        .collect();
    assert_eq!(compact_positions, vec![cm_pos + 1]);

    // Bug #2 negative guard: sticky_rejected_betas strips `compact-2026-01-12` and its edit.
    let mut rej_ctx = ctx.clone();
    rej_ctx
        .sticky_rejected_betas
        .push("compact-2026-01-12".to_owned());
    let out_rej = CcNativeBuilder.fill(&draft, &rej_ctx).unwrap();
    let rej_betas = out_rej
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(!rej_betas.contains(BETA_COMPACT_20260112));
    assert!(out_rej.payload.thinking.is_none());
    assert!(out_rej.payload.context_management.is_none());

    // Bug #3: top-level and tool_result `document` `source.type == "text"` preserved; PDF stays `"base64"`.
    let user0_blocks = out.payload.messages[0]["content"].as_array().unwrap();
    let text_doc = user0_blocks
        .iter()
        .find(|b| b["type"] == "document" && b["source"]["media_type"] == "text/plain")
        .expect("top-level text document");
    assert_eq!(text_doc["source"]["type"], "text");
    assert_eq!(
        text_doc["source"]["data"],
        "E2E plain text document payload 7788\nline 2\n"
    );
    assert_eq!(text_doc["cache_control"]["ttl"], "5m");
    let pdf_doc = user0_blocks
        .iter()
        .find(|b| b["type"] == "document" && b["source"]["media_type"] == "application/pdf")
        .expect("top-level pdf document");
    assert_eq!(pdf_doc["source"]["type"], "base64");
    assert_eq!(pdf_doc["source"]["data"], "JVBERi0xLjQK");

    let tr_content = out.payload.messages[2]["content"][0]["content"]
        .as_array()
        .unwrap();
    let tr_doc = tr_content
        .iter()
        .find(|b| b["type"] == "document")
        .expect("tool_result text document");
    assert_eq!(tr_doc["source"]["type"], "text");
    assert_eq!(tr_doc["source"]["media_type"], "text/plain");
    assert_eq!(tr_doc["source"]["data"], "tool_result plain text doc");

    // Stage 3 CRAG wire parity: caller request-class/subagent headers are stripped on managed
    // CRAG slots (always `main`/`main` unless classified as a pure `builtin_task_kind`).
    assert_eq!(
        out.headers.get("x-claude-code-request-class").unwrap(),
        "main"
    );
    assert_eq!(
        out.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    let mut fixed_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    fixed_ctx.fixed_official = true;
    let out_fixed = CcNativeBuilder.fill(&draft, &fixed_ctx).unwrap();
    assert_eq!(
        out_fixed
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "main"
    );
    assert_eq!(
        out_fixed.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );

    // Bug #4 negative guards:
    // (a) Non-official/spoofed caller cannot inject request-class headers -> falls back to `"main"`.
    let mut spoof_facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-5-5", true);
    spoof_facts.client_origin = ClientOrigin::SpoofedClaudeCode {
        reason: Some(CompactString::const_new("bad_ua")),
    };
    let mut spoof_req = NormalizedFlatRequest::new(spoof_facts);
    spoof_req.items.push(FlatItem::user_text(0, "hi"));
    spoof_req
        .passthrough
        .extra_fields
        .insert("inbound_cc_request_class".to_owned(), json!("subagent"));
    spoof_req
        .passthrough
        .extra_fields
        .insert("inbound_cc_1p_request_class".to_owned(), json!("subagent"));
    spoof_req.passthrough.extra_fields.insert(
        "inbound_cc_agent_id".to_owned(),
        json!("sub_explore_audit_01"),
    );
    spoof_req
        .passthrough
        .extra_fields
        .insert("inbound_cc_agent_type".to_owned(), json!("Explore"));
    spoof_req.passthrough.extra_fields.insert(
        "inbound_cc_parent_agent_id".to_owned(),
        json!("parent_agent_00"),
    );
    spoof_req
        .passthrough
        .extra_fields
        .insert("inbound_cc_is_subagent".to_owned(), json!(true));
    spoof_req.after_parse();
    let out_spoof = CcNativeBuilder
        .fill(
            &AttemptDraft::from_shared(Arc::new(spoof_req)),
            &SlotContext::new(TargetChannel::CcNativeCrag, "slot-1"),
        )
        .unwrap();
    assert_eq!(
        out_spoof
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "main"
    );
    assert_eq!(
        out_spoof.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    assert!(out_spoof.headers.get("x-claude-code-agent-id").is_none());
    assert!(out_spoof.headers.get("x-claude-code-agent-type").is_none());
    assert!(
        out_spoof
            .headers
            .get("x-claude-code-parent-agent-id")
            .is_none()
    );

    // (b) Raw caller `x-claude-code-request-class: compaction` without a verified pure `/compact`
    //     system prompt MUST NOT leak onto managed CRAG slots -> normalized to `main`/`main`.
    let mut partial_facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-5-5", true);
    partial_facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialAuxiliary,
        version: Some(CompactString::const_new("2.1.337")),
    };
    let mut partial_req = NormalizedFlatRequest::new(partial_facts);
    partial_req.items.push(FlatItem::user_text(0, "compact"));
    partial_req
        .passthrough
        .extra_fields
        .insert("inbound_cc_request_class".to_owned(), json!("compaction"));
    partial_req
        .passthrough
        .extra_fields
        .insert("inbound_cc_1p_request_class".to_owned(), json!("evil"));
    partial_req.after_parse();
    let out_partial = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(partial_req)), &ctx)
        .unwrap();
    assert_eq!(
        out_partial
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "main"
    );
    assert_eq!(
        out_partial
            .headers
            .get("x-claude-1p-request-class")
            .unwrap(),
        "main"
    );
}

pub(super) fn cc_native_rectifies_undeclared_tool_references_after_tool_choice_filtering() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
    for choice in [
        json!({"type": "none"}),
        json!({"type": "tool", "name": "keep"}),
        json!({"type": "auto"}),
    ] {
        let input = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 256,
            "tools": [
                {"name": "keep", "input_schema": {"type": "object"}},
                {"name": "deferred", "input_schema": {"type": "object"}, "defer_loading": true}
            ],
            "tool_choice": choice,
            "messages": [
                {"role": "user", "content": "Search"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "keep", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "text", "text": "unchanged"}, {"type": "tool_reference", "tool_name": "deferred"}
                ]}]}
            ]
        });
        let parsed = AnthropicWireParser
            .parse(input.to_string().as_bytes(), &HeaderMap::new())
            .unwrap();
        let out = CcNativeBuilder
            .fill(
                &AttemptDraft::from_shared(Arc::new(parsed)),
                &SlotContext::new(TargetChannel::CcNativeCrag, "slot-1"),
            )
            .unwrap();
        let present = choice["type"] == "auto";
        assert_eq!(
            out.payload
                .tools
                .as_ref()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "deferred")),
            present
        );
        let result = out
            .payload
            .messages
            .iter()
            .filter_map(|msg| msg["content"].as_array())
            .flatten()
            .find(|block| block["type"] == "tool_result")
            .unwrap();
        let expected = if present {
            json!({"type": "tool_reference", "tool_name": "deferred"})
        } else {
            json!({"type": "text", "text": "[tool_reference: deferred]"})
        };
        assert_eq!(
            result["content"],
            json!([{"type": "text", "text": "unchanged"}, expected]),
            "{choice}"
        );
    }
}

pub(super) fn cc_native_preserves_custom_tool_metadata_task_budget_and_compaction_open_loop_thinking()
 {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.params.thinking = ThinkingMode::Adaptive { display: None };
    req.passthrough.extra_fields.insert(
        "output_config_task_budget".to_owned(),
        json!({ "total": 50000 }),
    );
    req.tools.push(FlatToolDef {
        custom_tool: false,
        namespace: None,
        namespace_raw_name: None,
        namespace_description: None,
        name: "run_sql".to_owned(),
        description: Some("Query SQL".to_owned()),
        input_schema: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
        server_tool_type: None,
        raw_server_spec: Some(json!({
            "name": "run_sql",
            "allowed_callers": ["code_execution_20250825"],
            "input_examples": [{ "q": "SELECT 1" }]
        })),
        strict: None,
        defer_loading: false,
        eager_input_streaming: None,
        cache_ttl: None,
        cache_scope: None,
    });
    req.items = vec![
        FlatItem::user_text(0, "continue after compaction"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({ "type": "compaction", "content": "summary" }),
                }),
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
                name: "run_sql".to_owned(),
                args_json: "{\"q\":\"SELECT 1\"}".to_owned(),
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
                call_id: "toolu_1".to_owned(),
                tool_name: Some("run_sql".to_owned()),
                output_text: "1".to_owned(),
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
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-1");
    let out = CcNativeBuilder
        .fill_with_options(&draft, &ctx, &CcNativeBuildOptions::default())
        .unwrap();

    assert!(
        out.payload.thinking.is_some(),
        "leading compaction opaque block in open loop must not disable thinking"
    );
    let tools = out.payload.tools.as_ref().unwrap();
    assert_eq!(
        tools[0]["allowed_callers"],
        json!(["code_execution_20250825"])
    );
    assert_eq!(tools[0]["input_examples"], json!([{ "q": "SELECT 1" }]));
    assert_eq!(
        out.payload.output_config.as_ref().unwrap()["task_budget"],
        json!({ "total": 50000 })
    );
    let beta_hdr = out
        .headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(beta_hdr.contains(BETA_TASK_BUDGETS));
}

pub(super) fn cc_native_dangerous_tool_use_beta_and_safeguards_parity() {
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-safeguards");

    // 1. Non-empty array `safeguards` on `auto` model emits `dangerous-tool-use-2026-09-03` once
    //    and preserves `payload.safeguards`.
    let mut req_arr =
        NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Anthropic, "auto", true));
    req_arr.items.push(FlatItem::user_text(0, "run safe check"));
    req_arr.passthrough.safeguards = Some(json!([{ "type": "dangerous_tool_use" }]));
    req_arr.after_parse();
    let out_arr = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_arr)), &ctx)
        .unwrap();
    let arr_betas: Vec<&str> = out_arr
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(
        arr_betas
            .iter()
            .filter(|&&b| b == BETA_DANGEROUS_TOOL_USE)
            .count(),
        1,
        "auto mode with array safeguards must emit {BETA_DANGEROUS_TOOL_USE}: {arr_betas:?}"
    );
    assert_eq!(
        out_arr.payload.safeguards,
        Some(json!([{ "type": "dangerous_tool_use" }]))
    );

    // 2. Non-empty object `safeguards` emits `dangerous-tool-use-2026-09-03` and preserves `payload.safeguards`.
    let mut req_obj = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_obj.items.push(FlatItem::user_text(0, "run policy"));
    req_obj.passthrough.safeguards = Some(json!({ "policy": "strict" }));
    req_obj.after_parse();
    let out_obj = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_obj)), &ctx)
        .unwrap();
    let obj_betas: Vec<&str> = out_obj
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(
        obj_betas
            .iter()
            .filter(|&&b| b == BETA_DANGEROUS_TOOL_USE)
            .count(),
        1,
        "object safeguards must emit {BETA_DANGEROUS_TOOL_USE}: {obj_betas:?}"
    );
    assert_eq!(
        out_obj.payload.safeguards,
        Some(json!({ "policy": "strict" }))
    );

    // 3. Empty `safeguards` (`[]`, `{}`, `None`) never emits `dangerous-tool-use-2026-09-03`
    //    and does not leak an orphan `safeguards` field without the beta.
    for empty_sg in [None, Some(json!([])), Some(json!({}))] {
        let mut req_empty = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req_empty
            .items
            .push(FlatItem::user_text(0, "no safeguards"));
        req_empty.passthrough.safeguards = empty_sg.clone();
        req_empty.after_parse();
        let out_empty = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(req_empty)), &ctx)
            .unwrap();
        let empty_betas = out_empty
            .headers
            .get("anthropic-beta")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            !empty_betas.contains(BETA_DANGEROUS_TOOL_USE),
            "empty safeguards {empty_sg:?} must not emit {BETA_DANGEROUS_TOOL_USE}: {empty_betas}"
        );
        assert!(
            out_empty.payload.safeguards.is_none(),
            "empty safeguards {empty_sg:?} must not emit orphan payload.safeguards"
        );
    }

    // 4. `count_tokens` omits `dangerous-tool-use-2026-09-03` and strips `payload.safeguards`
    //    even when non-empty safeguards and inbound beta are present.
    let mut req_ct = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        false,
    ));
    req_ct.semantics.is_count_tokens = true;
    req_ct.items.push(FlatItem::user_text(0, "count tokens"));
    req_ct.passthrough.safeguards = Some(json!([{ "type": "dangerous_tool_use" }]));
    req_ct.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!([BETA_DANGEROUS_TOOL_USE]),
    );
    req_ct.after_parse();
    let out_ct = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_ct)), &ctx)
        .unwrap();
    let ct_betas = out_ct
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !ct_betas.contains(BETA_DANGEROUS_TOOL_USE),
        "count_tokens must omit {BETA_DANGEROUS_TOOL_USE}: {ct_betas}"
    );
    assert!(
        out_ct.payload.safeguards.is_none(),
        "count_tokens must strip payload.safeguards"
    );

    // 5. `sticky_rejected_betas` containing `dangerous-tool-use-2026-09-03` atomically strips
    //    both the beta header and `payload.safeguards`.
    let mut rej_ctx = ctx.clone();
    rej_ctx.sticky_rejected_betas = vec!["DANGEROUS-TOOL-USE-2026-09-03".to_owned()];
    let mut req_rej = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_rej.items.push(FlatItem::user_text(0, "rejected beta"));
    req_rej.passthrough.safeguards = Some(json!([{ "type": "dangerous_tool_use" }]));
    req_rej.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!([BETA_DANGEROUS_TOOL_USE]),
    );
    req_rej.after_parse();
    let out_rej = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_rej)), &rej_ctx)
        .unwrap();
    let rej_betas = out_rej
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !rej_betas.contains(BETA_DANGEROUS_TOOL_USE),
        "sticky_rejected_betas must omit {BETA_DANGEROUS_TOOL_USE}: {rej_betas}"
    );
    assert!(
        out_rej.payload.safeguards.is_none(),
        "sticky_rejected_betas must atomically strip payload.safeguards"
    );

    // 6. Stage 3 CRAG wire parity: caller `anthropic-beta: dangerous-tool-use-2026-09-03`
    //    override WITHOUT `safeguards` MUST NOT leak onto managed CRAG/SHM slots; when
    //    `safeguards` IS present, `dangerous-tool-use-2026-09-03` is still emitted once.
    let mut req_in_only = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_in_only
        .items
        .push(FlatItem::user_text(0, "inbound beta only"));
    req_in_only.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!([BETA_DANGEROUS_TOOL_USE]),
    );
    req_in_only.after_parse();
    let out_in_only = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_in_only)), &ctx)
        .unwrap();
    let in_only_betas: Vec<&str> = out_in_only
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(
        in_only_betas
            .iter()
            .filter(|&&b| b == BETA_DANGEROUS_TOOL_USE)
            .count(),
        0,
        "CRAG/SHM must not forward caller dangerous-tool-use beta override without safeguards"
    );
    assert!(out_in_only.payload.safeguards.is_none());

    let mut req_both = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_both
        .items
        .push(FlatItem::user_text(0, "inbound beta + safeguards"));
    req_both.passthrough.safeguards = Some(json!([{ "type": "dangerous_tool_use" }]));
    req_both.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!(format!("claude-code-20250219,{BETA_DANGEROUS_TOOL_USE}")),
    );
    req_both.after_parse();
    let out_both = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_both)), &ctx)
        .unwrap();
    let both_betas: Vec<&str> = out_both
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(
        both_betas
            .iter()
            .filter(|&&b| b == BETA_DANGEROUS_TOOL_USE)
            .count(),
        1,
        "must not duplicate {BETA_DANGEROUS_TOOL_USE}: {both_betas:?}"
    );
    assert_eq!(
        out_both.payload.safeguards,
        Some(json!([{ "type": "dangerous_tool_use" }]))
    );
}

pub(super) fn cc_native_compaction_2_1_337_parity_preserves_main_class_thinking_fallbacks_and_prev_msg()
 {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "acc-a");
    ctx.account_id = "b377e96c-6bea-4480-a13e-b0d8a101927d".into();
    ctx.previous_message_id = Some("msg_prev_turn_3".to_owned());

    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "x-claude-code-session-id",
        "7f070a86-5062-42c7-9f2f-e63f9ecf2091".parse().unwrap(),
    );
    hdrs.insert("x-claude-code-request-class", "compaction".parse().unwrap());
    hdrs.insert("x-claude-code-compaction", "manual".parse().unwrap());
    hdrs.insert("x-cc-compaction-request", "manual".parse().unwrap());

    let raw = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "fallbacks": [{"model": "claude-opus-5"}],
        "system": [{"type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations."}],
        "messages": [{"role": "user", "content": "compact conversation"}]
    }))
    .unwrap();
    let mut req = AnthropicWireParser.parse(&raw, &hdrs).unwrap();
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));

    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();
    assert_eq!(
        out.headers.get("x-claude-1p-request-class").unwrap(),
        "main",
        "compaction must default x-claude-1p-request-class to main"
    );
    assert_eq!(
        out.headers.get("x-claude-code-request-class").unwrap(),
        "compaction"
    );
    assert_eq!(
        out.headers.get("x-cc-compaction-request").unwrap(),
        "manual"
    );
    assert_eq!(
        out.headers.get("x-claude-code-compaction").unwrap(),
        "manual"
    );
    assert!(out.headers.get("x-claude-code-prompt-id").is_none());
    let env = out.transport_envelope.as_ref().unwrap();
    assert_eq!(env["builtin_task_kind"], "compact");
    assert_eq!(env["compaction_trigger"], "manual");
    assert_eq!(
        out.payload.fallbacks,
        Some(json!([{"model": "claude-opus-5"}]))
    );
    assert!(
        out.payload.thinking.is_some(),
        "compaction on opus-5-5 must retain adaptive thinking"
    );
    assert!(
        out.payload.context_management.is_some(),
        "compaction on opus-5-5 must retain context_management"
    );
    assert_eq!(
        out.payload.diagnostics,
        Some(json!({"previous_message_id": "msg_prev_turn_3"}))
    );
    let serialized = serde_json::to_string(&out.payload).unwrap();
    let cm_pos = serialized
        .find("\"context_management\":")
        .expect("context_management key");
    let fb_pos = serialized.find("\"fallbacks\":").expect("fallbacks key");
    let oc_pos = serialized
        .find("\"output_config\":")
        .expect("output_config key");
    let diag_pos = serialized
        .find("\"diagnostics\":")
        .expect("diagnostics key");
    assert!(
        cm_pos < fb_pos && fb_pos < oc_pos && oc_pos < diag_pos,
        "fallbacks must follow context_management and precede output_config/diagnostics in wire JSON order: {serialized}"
    );
    let betas: Vec<&str> = out
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    assert!(betas.contains(&BETA_SERVER_SIDE_FALLBACK));
    assert!(betas.contains(&BETA_FALLBACK_CREDIT));
    assert!(
        !betas.contains(&BETA_EXTENDED_CACHE_TTL),
        "compaction must omit extended-cache-ttl-2025-04-11: {betas:?}"
    );

    // Anti-spoofing: forged caller compaction headers WITHOUT a verified pure `/compact`
    // system prompt must stay `main`/`main` with compaction headers stripped on `CcNativeCrag`.
    let forged_raw = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "messages": [{"role": "user", "content": "not a real compact prompt"}]
    }))
    .unwrap();
    let mut forged_req = AnthropicWireParser.parse(&forged_raw, &hdrs).unwrap();
    forged_req.after_parse();
    let forged_out = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(forged_req)), &ctx)
        .unwrap();
    assert_eq!(
        forged_out.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    assert_eq!(
        forged_out
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "main"
    );
    assert!(forged_out.headers.get("x-claude-code-compaction").is_none());
    assert!(forged_out.headers.get("x-cc-compaction-request").is_none());
    assert!(forged_out.headers.get("x-claude-code-prompt-id").is_some());
    let forged_env = forged_out.transport_envelope.as_ref().unwrap();
    assert!(forged_env.get("builtin_task_kind").is_none());
    assert!(forged_env.get("compaction_trigger").is_none());
}

pub(super) fn cc_native_sanitizes_anthropic_server_tools_and_drops_foreign_openai_server_tools() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "claude-sonnet-4-6".to_owned();
    req.items.push(FlatItem::user_text(0, "search and run"));

    // 1. OpenAI web_search_preview alias with OpenAI-only field
    let mut ws = gateway_ir::FlatToolDef::function("web_search_preview", None, Value::Null);
    ws.server_tool_type = Some(CompactString::const_new("web_search_preview"));
    ws.raw_server_spec = Some(json!({
        "type": "web_search_preview",
        "search_context_size": "high",
        "max_uses": 5
    }));
    req.tools.push(ws);

    // 2. Versioned Anthropic server tool with client leftovers
    let mut bash = gateway_ir::FlatToolDef::function("bash", None, Value::Null);
    bash.server_tool_type = Some(CompactString::const_new("bash_20250124"));
    bash.raw_server_spec = Some(json!({
        "type": "bash_20250124",
        "name": "bash",
        "input_schema": { "type": "object" },
        "description": "should be stripped",
        "strict": true
    }));
    req.tools.push(bash);

    // 3. Unsupported OpenAI server tools that must be dropped
    for foreign in ["image_generation", "code_interpreter", "file_search", "mcp"] {
        let mut ft = gateway_ir::FlatToolDef::function(foreign, None, Value::Null);
        ft.server_tool_type = Some(CompactString::from(foreign));
        ft.raw_server_spec = Some(json!({ "type": foreign }));
        req.tools.push(ft);
    }

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-srv");
    let outbound = CcNativeBuilder::new().fill(&draft, &ctx).unwrap();
    let tools = outbound.payload.tools.expect("tools present");
    assert_eq!(
        tools.len(),
        2,
        "unsupported OpenAI server tools must be dropped: {tools:?}"
    );
    assert_eq!(tools[0]["type"], "web_search_20250305");
    assert_eq!(tools[0]["name"], "web_search");
    assert_eq!(tools[0]["max_uses"], 5);
    assert!(tools[0].get("search_context_size").is_none());
    assert_eq!(tools[1]["type"], "bash_20250124");
    assert!(tools[1].get("input_schema").is_none());
    assert!(tools[1].get("description").is_none());
    assert!(tools[1].get("strict").is_none());
}

#[test]
fn cc_native_strips_non_standard_tool_model_and_extension_fields() {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "claude-opus-5-5".to_owned();
    req.items.push(FlatItem::user_text(0, "review code"));

    // 1. Versioned server tool carrying non-Anthropic `model: "group/ds-km"` & extra fields
    let mut fetch = gateway_ir::FlatToolDef::function("web_fetch", None, Value::Null);
    fetch.server_tool_type = Some(CompactString::const_new("web_fetch_20250910"));
    fetch.raw_server_spec = Some(json!({
        "type": "web_fetch_20250910",
        "name": "web_fetch",
        "model": "group/ds-km",
        "vendor_ext": "drop_me",
        "max_uses": 3
    }));
    req.tools.push(fetch);

    // 2. Valid advisor tool carrying unknown extension flag `extra_flag` (stripped by allowlist)
    let mut adv_ok = gateway_ir::FlatToolDef::function("advisor", None, Value::Null);
    adv_ok.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    adv_ok.raw_server_spec = Some(json!({
        "type": "advisor_20260301",
        "name": "advisor",
        "model": "claude-opus-4-6",
        "max_uses": 1,
        "extra_flag": true
    }));
    req.tools.push(adv_ok);

    // 3. Regular function tool carrying `model` in raw_server_spec
    let mut fn_tool = gateway_ir::FlatToolDef::function(
        "Read",
        Some("read file".to_owned()),
        json!({"type": "object"}),
    );
    fn_tool.raw_server_spec = Some(json!({
        "name": "Read",
        "model": "group/ds-km",
        "allowed_callers": ["direct"]
    }));
    req.tools.push(fn_tool);

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-wl");
    let outbound = CcNativeBuilder::new().fill(&draft, &ctx).unwrap();
    let tools = outbound.payload.tools.expect("tools present");
    assert_eq!(tools.len(), 3);

    assert_eq!(tools[0]["type"], "web_fetch_20250910");
    assert_eq!(tools[0]["max_uses"], 3);
    assert!(tools[0].get("model").is_none());
    assert!(tools[0].get("vendor_ext").is_none());

    assert_eq!(tools[1]["type"], "advisor_20260301");
    assert_eq!(tools[1]["model"], "claude-opus-4-6");
    assert!(tools[1].get("extra_flag").is_none());

    assert_eq!(tools[2]["name"], "Read");
    assert_eq!(tools[2]["allowed_callers"], json!(["direct"]));
    assert!(tools[2].get("model").is_none());

    // 4. Advisor tool carrying bogus third-party model is rejected locally with InvalidDraft.
    let mut bad_adv_req = NormalizedFlatRequest::default();
    bad_adv_req.facts.requested_model = "claude-opus-5-5".to_owned();
    bad_adv_req
        .items
        .push(FlatItem::user_text(0, "review code"));
    let mut adv_bad = gateway_ir::FlatToolDef::function("advisor", None, Value::Null);
    adv_bad.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    adv_bad.raw_server_spec = Some(json!({
        "type": "advisor_20260301",
        "name": "advisor",
        "model": "group/ds-km",
        "max_uses": 2,
        "extra_flag": true
    }));
    bad_adv_req.tools.push(adv_bad);
    assert!(
        CcNativeBuilder::new()
            .fill(&AttemptDraft::from_shared(Arc::new(bad_adv_req)), &ctx)
            .is_err(),
        "advisor with non-Claude router model must be rejected locally"
    );
}

pub(super) fn cc_native_scrubs_dirty_tool_model_validates_advisor_and_flattens_root_schema_unions()
{
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-dirty");

    // 1. Strip `model: "group/master"` on non-advisor server tools + flatten root `type: "object"`
    //    with top-level `oneOf` / nested `allOf` + normalize invalid `server_tool_use.id`.
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "claude-sonnet-5-5".to_owned();
    req.items.push(FlatItem::user_text(0, "inspect"));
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
                    "id": "call-bad.server/id",
                    "name": "web_search",
                    "input": { "query": "rust" }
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
                    "type": "web_search_tool_result",
                    "tool_use_id": "call-bad.server/id",
                    "content": []
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem::user_text(2, "next"));

    let mut bash = FlatToolDef::function("bash", None, Value::Null);
    bash.server_tool_type = Some(CompactString::const_new("bash_20250124"));
    bash.raw_server_spec = Some(json!({
        "type": "bash_20250124",
        "name": "bash",
        "model": "group/master",
        "description": "dirty"
    }));
    req.tools.push(bash);

    let mut adv_ok = FlatToolDef::function("advisor", None, Value::Null);
    adv_ok.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    adv_ok.raw_server_spec = Some(json!({
        "type": "advisor_20260301",
        "name": "advisor",
        "model": "claude-opus-5.5",
        "max_uses": 3,
        "caching": { "type": "ephemeral" },
        "defer_loading": true,
        "input_schema": { "type": "object" },
        "extra_dirty_key": "drop_me"
    }));
    req.tools.push(adv_ok);

    req.tools.push(FlatToolDef::function(
        "fetch_resource",
        Some("Fetch URL or file".to_owned()),
        json!({
            "type": "object",
            "properties": { "timeout": { "type": "integer" } },
            "oneOf": [
                { "required": ["url"], "properties": { "url": { "type": "string" } } },
                { "required": ["file_path"], "properties": { "file_path": { "type": "string" } } }
            ]
        }),
    ));
    req.after_parse();

    let out = CcNativeBuilder::new()
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    let tools = out.payload.tools.as_ref().unwrap();
    assert_eq!(tools.len(), 3);
    assert!(
        tools[0].get("model").is_none(),
        "non-advisor model stripped"
    );
    assert_eq!(tools[1]["type"], "advisor_20260301");
    assert_eq!(tools[1]["model"], "claude-opus-5-5");
    assert_eq!(tools[1]["max_uses"], 3);
    assert!(tools[1].get("input_schema").is_none());
    assert!(tools[1].get("extra_dirty_key").is_none());

    let fetch_schema = &tools[2]["input_schema"];
    assert_eq!(fetch_schema["type"], "object");
    assert!(fetch_schema.get("oneOf").is_none());
    assert!(fetch_schema.get("allOf").is_none());
    assert!(fetch_schema.get("anyOf").is_none());
    assert!(fetch_schema["properties"].get("timeout").is_some());
    assert!(fetch_schema["properties"].get("url").is_some());
    assert!(fetch_schema["properties"].get("file_path").is_some());

    // Defense-in-depth server_tool_use.id normalized consistently across use + result.
    let asst_blocks = out.payload.messages[1]["content"].as_array().unwrap();
    let norm_id = asst_blocks[0]["id"].as_str().unwrap();
    assert!(gateway_proto::is_valid_anthropic_server_tool_use_id(
        norm_id
    ));
    assert_eq!(asst_blocks[1]["tool_use_id"], norm_id);

    // 2. Reject invalid advisor definitions locally with InvalidDraft (never reach upstream).
    let bad_advisors: Vec<(&str, &str, Value)> = vec![
        (
            "router_group_master",
            "advisor_20260301",
            json!({"type": "advisor_20260301", "name": "advisor", "model": "group/master"}),
        ),
        (
            "router_group_dskm",
            "advisor_20260301",
            json!({"type": "advisor_20260301", "name": "advisor", "model": "group/ds-km"}),
        ),
        (
            "missing_model",
            "advisor_20260301",
            json!({"type": "advisor_20260301", "name": "advisor"}),
        ),
        (
            "unversioned_type",
            "advisor",
            json!({"type": "advisor", "name": "advisor", "model": "claude-opus-4-6"}),
        ),
        (
            "wrong_name",
            "advisor_20260301",
            json!({"type": "advisor_20260301", "name": "my_advisor", "model": "claude-opus-4-6"}),
        ),
        (
            "zero_max_uses",
            "advisor_20260301",
            json!({"type": "advisor_20260301", "name": "advisor", "model": "claude-opus-4-6", "max_uses": 0}),
        ),
        (
            "bad_caching",
            "advisor_20260301",
            json!({"type": "advisor_20260301", "name": "advisor", "model": "claude-opus-4-6", "caching": {"type": "persistent"}}),
        ),
    ];
    for (label, srv_ty, spec_val) in bad_advisors {
        let mut bad_req = NormalizedFlatRequest::default();
        bad_req.facts.requested_model = "claude-sonnet-5-5".to_owned();
        bad_req.items.push(FlatItem::user_text(0, "hi"));
        let mut t = FlatToolDef::function("advisor", None, Value::Null);
        t.server_tool_type = Some(CompactString::from(srv_ty));
        t.raw_server_spec = Some(spec_val);
        bad_req.tools.push(t);
        bad_req.after_parse();
        assert!(
            CcNativeBuilder::new()
                .fill(&AttemptDraft::from_shared(Arc::new(bad_req)), &ctx)
                .is_err(),
            "advisor case `{label}` must be rejected locally"
        );
    }

    // 3. Reject advisor tool with missing `raw_server_spec` (no `model`) locally.
    let mut no_spec_adv = NormalizedFlatRequest::default();
    no_spec_adv.facts.requested_model = "claude-sonnet-5-5".to_owned();
    no_spec_adv.items.push(FlatItem::user_text(0, "hi"));
    let mut adv_no_spec = FlatToolDef::function("advisor", None, Value::Null);
    adv_no_spec.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
    no_spec_adv.tools.push(adv_no_spec);
    no_spec_adv.after_parse();
    assert!(
        CcNativeBuilder::new()
            .fill(&AttemptDraft::from_shared(Arc::new(no_spec_adv)), &ctx)
            .is_err(),
        "advisor tool without raw_server_spec/model must be rejected locally"
    );

    // 4. Reject duplicate advisor tools locally.
    let mut dup_req = NormalizedFlatRequest::default();
    dup_req.facts.requested_model = "claude-sonnet-5-5".to_owned();
    dup_req.items.push(FlatItem::user_text(0, "hi"));
    for _ in 0..2 {
        let mut t = FlatToolDef::function("advisor", None, Value::Null);
        t.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
        t.raw_server_spec = Some(json!({
            "type": "advisor_20260301",
            "name": "advisor",
            "model": "claude-opus-4-6"
        }));
        dup_req.tools.push(t);
    }
    dup_req.after_parse();
    assert!(
        CcNativeBuilder::new()
            .fill(&AttemptDraft::from_shared(Arc::new(dup_req)), &ctx)
            .is_err(),
        "duplicate advisor tools must be rejected locally"
    );

    // 5. Reject top-level `oneOf` with non-object branches even when root `"type": "object"` is set.
    let mut bad_union = NormalizedFlatRequest::default();
    bad_union.facts.requested_model = "claude-sonnet-5-5".to_owned();
    bad_union.items.push(FlatItem::user_text(0, "hi"));
    bad_union.tools.push(FlatToolDef::function(
        "bad_union_tool",
        None,
        json!({
            "type": "object",
            "oneOf": [
                { "type": "string" },
                { "type": "number" }
            ]
        }),
    ));
    bad_union.after_parse();
    assert!(
        CcNativeBuilder::new()
            .fill(&AttemptDraft::from_shared(Arc::new(bad_union)), &ctx)
            .is_err(),
        "root oneOf with non-object branches must be rejected locally"
    );
}
