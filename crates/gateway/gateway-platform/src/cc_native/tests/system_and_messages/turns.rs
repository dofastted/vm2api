use super::*;

pub(in crate::cc_native::tests) fn c3_rules_2_and_3_leading_user_synthesis_sandwich_folding_and_pure_control_exemption()
 {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "claude-opus-5-5",
        true,
    ));
    req.directives
        .push(SystemDirective::custom_leading("Top rule"));
    req.items
        .push(FlatItem::assistant_text(0, "Prior assistant"));
    req.items.push(FlatItem::user_text(1, "User A"));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::Developer,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: "Mid dynamic hint".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: String::new(),
        cache_control: None,
        turn_controls: Some(TurnControls {
            output_config: Some(json!({"effort": "high"})),
            clear_at: None,
            cache_control: None,
        }),
    });
    req.items.push(FlatItem::user_text(1, "User B"));
    req.items
        .push(FlatItem::assistant_text(2, "Completed turn"));
    req.semantics.last_is_turn = true;

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();

    let msgs = &out.payload.messages;
    assert_eq!(msgs[0]["role"], "user");
    assert!(
        msgs[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Top rule")
    );
    assert_eq!(msgs[1]["role"], "assistant");

    assert_eq!(msgs[2]["role"], "user");
    let u_blocks = msgs[2]["content"].as_array().unwrap();
    assert!(u_blocks.iter().any(|b| {
        b["text"]
            .as_str()
            .is_some_and(|t| t == "<system-reminder>\nMid dynamic hint\n</system-reminder>")
    }));

    assert_eq!(msgs[3]["role"], "system");
    assert_eq!(msgs[3]["content"], json!([]));
    assert_eq!(msgs[3]["output_config"], json!({"effort": "high"}));

    assert_eq!(msgs.last().unwrap()["role"], "user");
}

pub(in crate::cc_native::tests) fn universal_boilerplate_strip_tool_result_anchor_empty_system_and_turn1_turn2_prefix()
 {
    let mut req_bp_only = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "claude-sonnet-5-5",
        true,
    ));
    req_bp_only.directives.push(SystemDirective::custom_leading(
        "You are Claude Code, Anthropic's official CLI for Claude.\n# Harness\n - Prefer the dedicated file/search tools over shell commands when one fits.",
    ));
    req_bp_only.items.push(FlatItem::user_text(0, "Say hi"));
    req_bp_only.after_parse();

    let draft_bp = AttemptDraft::from_shared(Arc::new(req_bp_only));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    ctx.fixed_official = true;
    ctx.persona_preset = Some(CompactString::const_new("official_full"));
    let out_bp = CcNativeBuilder.fill(&draft_bp, &ctx).unwrap();
    let bp_msgs_json = serde_json::to_string(&out_bp.payload.messages).unwrap();
    assert!(!bp_msgs_json.contains("<system-reminder>"));
    assert!(!bp_msgs_json.contains("Anthropic's official CLI"));

    let mut req_tr = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_tr.directives.push(SystemDirective::custom_leading(
        "Custom rule for tool follow-up.",
    ));
    req_tr.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "toolu_anchor_1".to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "file contents".to_owned(),
            attachments: vec![],
            is_error: false,
            loaded_tools: vec![],
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_tr.items.push(FlatItem::user_text(0, "Summarize this."));
    let draft_tr = AttemptDraft::from_shared(Arc::new(req_tr));
    let out_tr = CcNativeBuilder.fill(&draft_tr, &ctx).unwrap();
    let blocks = out_tr.payload.messages[0]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "file contents");
    assert_eq!(blocks[1]["type"], "text");
    assert_eq!(blocks[1]["text"].as_str().unwrap(), "Summarize this.");
    assert_eq!(blocks[2]["type"], "text");
    assert!(
        blocks[2]["text"]
            .as_str()
            .unwrap()
            .contains("Custom rule for tool follow-up.")
    );

    let mut req_p = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_p.items.push(FlatItem::user_text(0, "Inspect"));
    req_p.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_anchor_1".to_owned(),
            name: "Read".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_p.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "toolu_anchor_1".to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "file contents".to_owned(),
            attachments: vec![],
            is_error: false,
            loaded_tools: vec![],
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_p.items.push(FlatItem::user_text(2, "Summarize."));
    let draft_p = AttemptDraft::from_shared(Arc::new(req_p));
    let out_p = CcNativeBuilder.fill(&draft_p, &ctx).unwrap();
    let p_blocks = out_p.payload.messages[2]["content"].as_array().unwrap();
    assert_eq!(p_blocks[0]["type"], "tool_result");
    assert_eq!(p_blocks[0]["tool_use_id"], "toolu_anchor_1");
    assert_eq!(p_blocks[1]["type"], "text");
    assert_eq!(p_blocks[1]["text"], "Summarize.");

    let mut req_t1 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_t1
        .directives
        .push(SystemDirective::custom_leading("Be concise."));
    req_t1.items.push(FlatItem::user_text(0, "Turn one prompt"));
    req_t1.after_parse();

    let mut req_t2 = req_t1.clone();
    req_t2
        .items
        .push(FlatItem::assistant_text(1, "Turn one reply"));
    req_t2.items.push(FlatItem::user_text(2, "Turn two prompt"));
    req_t2.after_parse();

    let out_t1 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_t1)), &ctx)
        .unwrap();
    let out_t2 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_t2)), &ctx)
        .unwrap();
    assert_eq!(out_t1.payload.system, out_t2.payload.system);
    assert_eq!(out_t1.payload.messages.len(), 1);
    assert_eq!(out_t2.payload.messages.len(), 3);
    assert_eq!(
        out_t1.payload.messages[0]["content"][0]["text"],
        out_t2.payload.messages[0]["content"][0]["text"]
    );
    assert_eq!(
        out_t1.payload.messages[0]["content"][1]["text"],
        out_t2.payload.messages[0]["content"][1]["text"]
    );
}

pub(in crate::cc_native::tests) fn third_party_system_and_reminders_placed_below_user_body_and_near_cc_stripped()
 {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;
    use gateway_proto::wire::openai_chat::OpenAiChatWireParser;

    let near_cc_harness = concat!(
        "You are Claude Code, Anthropic's official CLI for Claude.\n\n",
        "IMPORTANT: Assist with authorized security testing, defensive security, CTF challenges, ",
        "and educational contexts. Refuse requests for destructive techniques, DoS attacks, ",
        "mass targeting, supply chain compromise, or detection evasion for malicious goals. ",
        "Dual-use security tools (C2 frameworks, credential testing, exploit development) require ",
        "clear authorization context: pentesting engagements, CTF competitions, security research, ",
        "or defensive use cases.\n\n",
        "Always reply with concise bullet points for deployment checks."
    );
    let raw_anth = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1024,
        "system": [{ "type": "text", "text": near_cc_harness }],
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "<system-reminder>\nWorkspace branch: main\n</system-reminder>" },
                { "type": "text", "text": "Fix the parser bug." }
            ]
        }]
    }))
    .unwrap();
    let mut req_t1 = AnthropicWireParser
        .parse_normalized(&raw_anth, &HeaderMap::new())
        .unwrap();
    req_t1.after_parse();
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-tp");
    ctx.fixed_official = true;

    let out_t1 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_t1.clone())), &ctx)
        .unwrap();
    let m0_blocks = out_t1.payload.messages[0]["content"].as_array().unwrap();
    assert_eq!(m0_blocks.len(), 3);
    assert_eq!(m0_blocks[0]["text"], "Fix the parser bug.");
    let relocated_sys = m0_blocks[1]["text"].as_str().unwrap();
    assert!(relocated_sys.starts_with("<system-reminder>\n"));
    assert!(relocated_sys.contains("Always reply with concise bullet points"));
    assert!(!relocated_sys.contains("You are Claude Code"));
    assert!(!relocated_sys.contains("C2 frameworks"));
    let inbound_rem = m0_blocks[2]["text"].as_str().unwrap();
    assert!(inbound_rem.contains("Workspace branch: main"));

    let mut req_t2 = req_t1;
    req_t2
        .items
        .push(FlatItem::assistant_text(1, "Investigating now."));
    req_t2.items.push(FlatItem::user_text(2, "Show the diff."));
    req_t2.after_parse();
    let out_t2 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_t2)), &ctx)
        .unwrap();
    let strip_cc = |v: &Value| {
        let mut cloned = v.clone();
        if let Some(arr) = cloned.get_mut("content").and_then(Value::as_array_mut) {
            for b in arr {
                if let Some(o) = b.as_object_mut() {
                    o.remove("cache_control");
                }
            }
        }
        cloned
    };
    assert_eq!(
        strip_cc(&out_t1.payload.messages[0]),
        strip_cc(&out_t2.payload.messages[0]),
        "messages[0] must remain byte-identical from Turn 1 to Turn 2"
    );

    let raw_oai = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "messages": [
            { "role": "system", "content": "Prefer strict TypeScript." },
            { "role": "user", "content": "<system-reminder>\nCurrent file: app.ts\n</system-reminder>\nExplain line 42." }
        ]
    }))
    .unwrap();
    let mut req_oai = OpenAiChatWireParser
        .parse_normalized(&raw_oai, &HeaderMap::new())
        .unwrap();
    req_oai.after_parse();
    let out_oai = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_oai)), &ctx)
        .unwrap();
    let oai_blocks = out_oai.payload.messages[0]["content"].as_array().unwrap();
    assert_eq!(oai_blocks.len(), 3);
    assert_eq!(oai_blocks[0]["text"], "Explain line 42.");
    assert!(
        oai_blocks[1]["text"]
            .as_str()
            .unwrap()
            .contains("Prefer strict TypeScript.")
    );
    assert!(
        oai_blocks[2]["text"]
            .as_str()
            .unwrap()
            .contains("Current file: app.ts")
    );

    let raw_4195_user = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1024,
        "stream": true,
        "tools": [
            { "name": "Bash", "description": "Run bash", "input_schema": { "type": "object", "properties": { "command": { "type": "string" } } } }
        ],
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Run echo hello" }] },
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_4195_u", "name": "Bash", "input": { "command": "echo hello" } }] },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_4195_u", "content": "hello\n" },
                    { "type": "text", "text": "<total_tokens>14649768 tokens left</total_tokens>", "cache_control": { "type": "ephemeral", "ttl": "5m" } }
                ]
            }
        ]
    }))
    .unwrap();
    let mut req_4195 = AnthropicWireParser
        .parse_normalized(&raw_4195_user, &HeaderMap::new())
        .unwrap();
    req_4195.after_parse();
    let out_4195 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_4195)), &ctx)
        .unwrap();
    let last_user_blocks = out_4195.payload.messages[2]["content"].as_array().unwrap();
    assert_eq!(
        last_user_blocks.len(),
        1,
        "trailing <total_tokens> noise block must be stripped from role:user: {last_user_blocks:?}"
    );
    assert_eq!(last_user_blocks[0]["type"], "tool_result");
    assert_eq!(
        last_user_blocks[0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" }),
        "cache_control (including ttl) must migrate back onto preceding tool_result"
    );
}

pub(in crate::cc_native::tests) fn cc_native_merges_stripped_env_output_config_into_sibling_tool_addition_without_empty_message()
 {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-018");
    let headers = HeaderMap::new();
    let advisor_tool = json!({
        "defer_loading": true,
        "model": "claude-opus-5.5",
        "name": "advisor",
        "type": "advisor_20260301"
    });
    let env_text = "# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /Users/dev/workspace\n - Platform: darwin\n - Shell: zsh\n";
    let tool_add_block = json!({
        "type": "tool_addition",
        "tool": { "type": "tool_reference", "name": "advisor" },
        "cache_control": { "type": "ephemeral" }
    });

    for (label, sys_blocks) in [
        (
            "env_then_tool_addition",
            vec![
                json!({ "type": "text", "text": env_text }),
                tool_add_block.clone(),
            ],
        ),
        (
            "tool_addition_then_env",
            vec![
                tool_add_block.clone(),
                json!({ "type": "text", "text": env_text }),
            ],
        ),
        ("tool_addition_only", vec![tool_add_block.clone()]),
    ] {
        let raw = serde_json::to_vec(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 128000,
            "stream": true,
            "thinking": { "type": "adaptive", "display": "updates" },
            "output_config": { "effort": "medium" },
            "context_management": { "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }] },
            "tools": [advisor_tool],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "<system-reminder>\nProject rules\n</system-reminder>" },
                        { "type": "text", "text": "接手服务器升级任务" }
                    ]
                },
                {
                    "role": "system",
                    "output_config": { "effort": "medium" },
                    "content": sys_blocks
                }
            ]
        }))
        .unwrap();
        let parsed = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(parsed)), &ctx)
            .unwrap();
        let msgs = &out.payload.messages;
        assert_eq!(
            msgs.len(),
            2,
            "{label}: must emit exactly 2 messages without a dangling empty messages[2]: {msgs:?}"
        );
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[1]["role"], "system");
        assert_eq!(
            msgs[1]["output_config"],
            json!({ "effort": "medium" }),
            "{label}: output_config must be preserved on messages[1]"
        );
        let m1_blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(
            m1_blocks.len(),
            1,
            "{label}: messages[1].content must contain only the tool_addition block: {m1_blocks:?}"
        );
        assert_eq!(m1_blocks[0]["type"], "tool_addition");
        assert_eq!(m1_blocks[0]["tool"]["name"], "advisor");
        for (i, msg) in msgs.iter().enumerate() {
            assert!(
                msg["content"].as_array().is_some_and(|a| !a.is_empty()),
                "{label}: messages[{i}] must have non-empty content: {msg}"
            );
        }
        let wire_adv = &out.payload.tools.as_ref().unwrap()[0];
        assert_eq!(wire_adv["model"], "claude-opus-5-5");
    }
}

pub(in crate::cc_native::tests) fn cc_native_repairs_orphan_tool_use_and_avoids_interposed_system_turn_between_tool_pair()
 {
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-orphan");

    let mut req_interposed = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_interposed
        .items
        .push(FlatItem::user_text(0, "run tool"));
    req_interposed.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_pair_1".to_owned(),
            name: "Read".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_interposed.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: String::new(),
        cache_control: None,
        turn_controls: Some(TurnControls {
            output_config: Some(json!({ "effort": "high" })),
            clear_at: None,
            cache_control: None,
        }),
    });
    req_interposed.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "toolu_pair_1".to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "real file contents".to_owned(),
            attachments: Vec::new(),
            loaded_tools: Vec::new(),
            is_error: false,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_interposed.after_parse();
    let out_interposed = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_interposed)), &ctx)
        .unwrap();
    let msgs = &out_interposed.payload.messages;
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[2]["role"], "user");
    assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_pair_1");
    assert_eq!(msgs[2]["content"][0]["content"], "real file contents");
    assert_eq!(msgs[3]["role"], "system");
    assert_eq!(msgs[3]["output_config"], json!({ "effort": "high" }));

    let mut req_orphan = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        false,
    ));
    req_orphan.items.push(FlatItem::user_text(0, "start"));
    req_orphan.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_missing_res".to_owned(),
            name: "Bash".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_orphan.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "toolu_stale_orphan".to_owned(),
            tool_name: Some("Bash".to_owned()),
            output_text: "stale result text".to_owned(),
            attachments: Vec::new(),
            loaded_tools: Vec::new(),
            is_error: false,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_orphan.items.push(FlatItem::user_text(2, "continue"));
    req_orphan.after_parse();
    let out_orphan = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_orphan)), &ctx)
        .unwrap();
    let u2_blocks = out_orphan.payload.messages[2]["content"]
        .as_array()
        .unwrap();
    assert_eq!(u2_blocks[0]["type"], "tool_result");
    assert_eq!(u2_blocks[0]["tool_use_id"], "toolu_missing_res");
    assert_eq!(u2_blocks[0]["is_error"], true);
    assert!(
        !u2_blocks
            .iter()
            .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "toolu_stale_orphan"),
        "orphan tool_result must be downgraded to plain text: {u2_blocks:?}"
    );
    assert!(u2_blocks.iter().any(|b| {
        let text = b["text"].as_str().unwrap_or("");
        b["type"] == "text" && text.contains("stale result text")
    }));

    let mut req_trailing = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-5",
        false,
    ));
    req_trailing.params.thinking = gateway_ir::ThinkingMode::Disabled;
    req_trailing.items.push(FlatItem::user_text(0, "go"));
    req_trailing.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_trailing_1".to_owned(),
            name: "Read".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_trailing.after_parse();
    let out_trailing = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_trailing)), &ctx)
        .unwrap();
    let last = out_trailing.payload.messages.last().unwrap();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"][0]["type"], "tool_result");
    assert_eq!(last["content"][0]["tool_use_id"], "toolu_trailing_1");

    let mut req_empty_id = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-5",
        false,
    ));
    req_empty_id.params.thinking = gateway_ir::ThinkingMode::Disabled;
    req_empty_id.items.push(FlatItem::user_text(0, "hello"));
    req_empty_id.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "   ".to_owned(),
            name: "Read".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_empty_id.items.push(FlatItem::user_text(2, "next"));
    let out_empty_id = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_empty_id)), &ctx)
        .unwrap();
    let asst_blocks = out_empty_id.payload.messages[1]["content"]
        .as_array()
        .unwrap();
    assert!(
        !asst_blocks.is_empty(),
        "assistant turn must never emit empty content array after dropping empty-id tool_use"
    );
    assert_eq!(asst_blocks[0]["type"], "text");
}
