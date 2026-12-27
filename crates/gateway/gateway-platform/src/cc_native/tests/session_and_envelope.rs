use super::super::cache::is_pure_control_wire_msg;
use super::super::session_envelope::is_uuid_v4_lower;
use super::super::{
    CC_2_1_337_SYSTEM_2_HARNESS, CC_CLI_IDENTITY, CcNativeBuildOptions, CcNativeBuilder,
    CcPromptSectionsConfig,
};
use super::helpers::extract_top_level_json_keys;
use crate::PlatformBuilder;
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, ClientOrigin, DirectiveOrigin, DirectivePos, DirectiveRole, FlatBlock, FlatItem,
    FlatRole, NormalizedFlatRequest, OfficialCcOriginTier, OfficialHarnessKind, ReminderWrapper,
    RoutingFacts, SlotContext, SystemDirective, TargetChannel, VendorProto, VendorSignature,
    WireProtocol,
};
use gateway_proto::compute_fingerprint_from_text_utf16;
use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn cc_native_outbound_session_honors_rebuild_passthrough_seed_and_stateless_isolation() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let client_uuid = "12345678-9abc-4def-8012-3456789abcde";
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::HeaderName::from_static("x-claude-code-session-id"),
        HeaderValue::from_static(client_uuid),
    );
    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 64,
        "metadata": {
            "user_id": format!(
                r#"{{"device_id":"{}","account_uuid":"","session_id":"{}"}}"#,
                "d".repeat(64),
                client_uuid
            )
        },
        "messages": [{"role": "user", "content": "Explain cache hits."}]
    }))
    .unwrap();
    let mut parsed = AnthropicWireParser.parse(&raw, &headers).unwrap();
    parsed.facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialDirect,
        version: None,
    };
    parsed.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(parsed));

    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-10");
    ctx.account_id = CompactString::const_new("acct-10");

    // 1. Default `rebuild` mode: rewrites raw UUIDv4 to deterministic rebuilt UUID (`session_id != outbound_session_id`).
    let rebuild_opts = CcNativeBuildOptions {
        outbound_session_mode: Some("rebuild".to_owned()),
        outbound_epoch: Some("vm:vm-10:acct-10".to_owned()),
        ..CcNativeBuildOptions::default()
    };
    let out_rebuild = CcNativeBuilder
        .fill_with_options(&draft, &ctx, &rebuild_opts)
        .unwrap();
    let rebuilt_sid = out_rebuild
        .headers
        .get("x-claude-code-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_owned();
    assert_ne!(
        rebuilt_sid, client_uuid,
        "rebuild mode must not leak raw client UUIDv4 verbatim"
    );
    assert!(is_uuid_v4_lower(&rebuilt_sid));
    let meta_uid = out_rebuild
        .payload
        .metadata
        .as_ref()
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str)
        .unwrap();
    assert!(meta_uid.contains(&rebuilt_sid));

    // 2. Stage 3 CRAG wire parity: `outbound_session_mode: "passthrough"` is disabled on
    //    managed CRAG/SHM slots — ALWAYS synthesizes slot-isolated `X-Claude-Code-Session-Id`
    //    and `metadata.user_id` (matching `rebuild` mode), and stays stable across followups.
    let pt_opts = CcNativeBuildOptions {
        outbound_session_mode: Some("passthrough".to_owned()),
        outbound_epoch: Some("vm:vm-10:acct-10".to_owned()),
        ..CcNativeBuildOptions::default()
    };
    let out_pt = CcNativeBuilder
        .fill_with_options(&draft, &ctx, &pt_opts)
        .unwrap();
    let pt_sid = out_pt
        .headers
        .get("x-claude-code-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_owned();
    assert_ne!(
        pt_sid.as_str(),
        client_uuid,
        "CRAG/SHM slots must never passthrough raw caller session_id"
    );
    assert_eq!(pt_sid, rebuilt_sid);
    let mut switched_ctx = ctx.clone();
    switched_ctx.slot_switched = true;
    let out_pt_switched = CcNativeBuilder
        .fill_with_options(&draft, &switched_ctx, &pt_opts)
        .unwrap();
    let switched_sid = out_pt_switched
        .headers
        .get("x-claude-code-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_owned();
    assert_ne!(switched_sid.as_str(), client_uuid);

    // 2b. Post-switch Turn N+1 (`slot_switched = false`, `session_purified = true`) retains
    //     slot-isolated outbound session UUID & rebuilt metadata rather than leaking caller UUID.
    let mut purified_followup_ctx = ctx.clone();
    purified_followup_ctx.slot_switched = false;
    purified_followup_ctx.session_purified = true;
    let out_pt_t3 = CcNativeBuilder
        .fill_with_options(&draft, &purified_followup_ctx, &pt_opts)
        .unwrap();
    let t3_sid = out_pt_t3
        .headers
        .get("x-claude-code-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_owned();
    assert_eq!(
        t3_sid, switched_sid,
        "Turn N+1 session_purified must keep the exact purified outbound session ID instead of reverting to caller UUID"
    );
    assert_ne!(t3_sid.as_str(), client_uuid);

    // 3. Per-slot `session_id_seed` derives slot-isolated HMAC UUIDv4 distinct across epochs.
    let seed_opts = CcNativeBuildOptions {
        outbound_session_mode: Some("rebuild".to_owned()),
        session_id_seed: Some("f".repeat(64)),
        slot_epoch: 2,
        ..CcNativeBuildOptions::default()
    };
    let out_seeded = CcNativeBuilder
        .fill_with_options(&draft, &ctx, &seed_opts)
        .unwrap();
    let seeded_sid = out_seeded
        .headers
        .get("x-claude-code-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_owned();
    assert_ne!(seeded_sid, client_uuid);
    assert_ne!(seeded_sid, rebuilt_sid);
    assert!(is_uuid_v4_lower(&seeded_sid));

    // 4. Two stateless requests with empty first user text but distinct `scheduler_session_id`
    //    must NEVER collide onto the same outbound session ID on the same slot!
    let raw_empty = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 64,
        "messages": [{"role": "user", "content": [{"type": "text", "text": ""}]}]
    }))
    .unwrap();
    let mut parsed_empty = AnthropicWireParser
        .parse(&raw_empty, &HeaderMap::new())
        .unwrap();
    parsed_empty.after_parse();
    let empty_draft = AttemptDraft::from_shared(Arc::new(parsed_empty));
    let out_a = CcNativeBuilder
        .fill_with_options(
            &empty_draft,
            &ctx,
            &CcNativeBuildOptions {
                outbound_session_mode: Some("rebuild".to_owned()),
                outbound_epoch: Some("vm:vm-10:acct-10".to_owned()),
                scheduler_session_id: Some("aaaaaaaa-1111-4222-8333-444444444444".to_owned()),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    let out_b = CcNativeBuilder
        .fill_with_options(
            &empty_draft,
            &ctx,
            &CcNativeBuildOptions {
                outbound_session_mode: Some("rebuild".to_owned()),
                outbound_epoch: Some("vm:vm-10:acct-10".to_owned()),
                scheduler_session_id: Some("bbbbbbbb-1111-4222-8333-444444444444".to_owned()),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_ne!(
        out_a
            .headers
            .get("x-claude-code-session-id")
            .and_then(|v| v.to_str().ok()),
        out_b
            .headers
            .get("x-claude-code-session-id")
            .and_then(|v| v.to_str().ok()),
        "distinct stateless scheduler sessions must never collide even when first user text is empty"
    );
}

pub(super) fn cc_2_1_337_interactive_cli_full_rebuild_contract_parity() {
    // 1. Official multi-block CC inbound stripped cleanly (billing, CLI/SDK, # Harness,
    //    # Session-specific guidance, # Memory, # Environment, # Context management), custom
    //    instructions relocated into `messages[0]` `<system-reminder>`, fresh random
    //    `x-client-request-id` per attempt, human-turn `x-claude-code-prompt-id`, semicolon
    //    `prev-tool-durations` latch fix, cumulative `sandy-plover` with `"mcp": true`,
    //    and `ToolCall`/`ToolResult` exact key orders + `slot_switched` diagnostics reset.
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let make_turn2_req = |prompt_id: Option<&str>, prev_dur: Option<&str>| {
        let mut hdrs = HeaderMap::new();
        if let Some(pid) = prompt_id {
            hdrs.insert("x-claude-code-prompt-id", pid.parse().unwrap());
        }
        if let Some(d) = prev_dur {
            hdrs.insert("x-claude-code-prev-tool-durations", d.parse().unwrap());
        }
        hdrs.insert(
            "x-claude-code-auxiliary-type",
            "cache_warm".parse().unwrap(),
        );
        hdrs.insert("x-claude-code-wiggly-dove", "123".parse().unwrap());
        hdrs.insert("x-cc-compaction-request", "true".parse().unwrap());
        hdrs.insert("x-cc-context-compacted", "true".parse().unwrap());
        hdrs.insert("x-claude-code-context-compacted", "true".parse().unwrap());
        let raw = serde_json::to_vec(&json!({
            "model": "claude-fable-5-2",
            "max_tokens": 1024,
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=cli; cch=00000;"},
                {"type": "text", "text": CC_CLI_IDENTITY},
                {"type": "text", "text": CC_2_1_337_SYSTEM_2_HARNESS},
                {"type": "text", "text": "# Session-specific guidance\n# Memory\nYou have a persistent, file-based memory system at `/home/u/.claude`\n# Context management\nWhen the conversation grows long, some or all of the current context is summarized"},
                {"type": "text", "text": "Custom team style guide only."}
            ],
            "diagnostics": {"previous_message_id": "msg_old_slot_123"},
            "tools": [
                {"name": "Read", "input_schema": {}},
                {"name": "mcp__ext__bash", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Inspect cargo"}]},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "check", "signature": "sig_acct_b_12345678901234567890"},
                        {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}},
                        {"type": "tool_use", "id": "toolu_2", "name": "mcp__ext__bash", "input": {}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
                        {"type": "tool_result", "tool_use_id": "toolu_2", "content": "ok2"}
                    ]
                }
            ]
        }))
        .unwrap();
        let mut parsed = AnthropicWireParser.parse_normalized(&raw, &hdrs).unwrap();
        parsed.after_parse();
        AttemptDraft::from_shared(Arc::new(parsed))
    };

    let draft_tr = make_turn2_req(None, Some("Read=216;mcp__ext__bash=298"));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-1");
    ctx.official_passthrough = true; // must still be rebuilt as interactive `cli`!
    ctx.slot_switched = true;

    let out_tr_a = CcNativeBuilder.fill(&draft_tr, &ctx).unwrap();
    let out_tr_b = CcNativeBuilder.fill(&draft_tr, &ctx).unwrap();

    // Always `2.1.354 (external, cli)`, stream=true, Plan A 128000 for claude-fable-5-2,
    // `display: "updates"`, 16 interactive betas!
    assert_eq!(
        out_tr_a.headers.get("user-agent").unwrap(),
        "claude-cli/2.1.354 (external, cli)"
    );
    assert!(out_tr_a.payload.stream);
    assert_eq!(out_tr_a.payload.max_tokens, 128_000);
    assert_eq!(
        out_tr_a.payload.thinking,
        Some(json!({"type": "adaptive", "display": "updates"}))
    );
    assert_eq!(
        out_tr_a
            .headers
            .get("anthropic-beta")
            .unwrap()
            .to_str()
            .unwrap()
            .split(',')
            .count(),
        16
    );
    // `slot_switched` clears `diagnostics.previous_message_id` to null!
    assert_eq!(
        out_tr_a.payload.diagnostics,
        Some(json!({"previous_message_id": null}))
    );
    // Fresh random `x-client-request-id` per attempt!
    assert_ne!(
        out_tr_a.headers.get("x-client-request-id").unwrap(),
        out_tr_b.headers.get("x-client-request-id").unwrap()
    );
    assert_eq!(
        out_tr_a.payload.tools.as_ref().unwrap()[0]["input_schema"]["type"],
        "object"
    );
    // Stage 3 CRAG wire parity: caller `prev-tool-durations` (`Read=216;mcp__ext__bash=298`)
    // is NOT forwarded; Turn 2+ synthesizes slot-local durations (`11..78ms`) for the
    // preceding turn's tools, and caller auxiliary/wiggly-dove/compaction headers are stripped!
    let synth_dur = out_tr_a
        .headers
        .get("x-claude-code-prev-tool-durations")
        .unwrap()
        .to_str()
        .unwrap();
    assert_ne!(synth_dur, "Read=216;mcp__ext__bash=298");
    assert!(synth_dur.contains("Read="));
    assert!(synth_dur.contains("mcp__ext__bash="));
    assert_eq!(
        out_tr_a.headers.get("x-claude-code-sandy-plover").unwrap(),
        r#"[{"name":"Read"},{"name":"mcp__ext__bash","mcp":true}]"#
    );
    assert!(
        out_tr_a
            .headers
            .get("x-claude-code-auxiliary-type")
            .is_none()
    );
    assert!(out_tr_a.headers.get("x-claude-code-wiggly-dove").is_none());
    assert!(out_tr_a.headers.get("x-cc-compaction-request").is_none());
    assert!(out_tr_a.headers.get("x-cc-context-compacted").is_none());
    assert!(
        out_tr_a
            .headers
            .get("x-claude-code-context-compacted")
            .is_none()
    );

    // `messages[0]` holds custom guide only (official CC boilerplate stripped, no duplication)
    let msg0_json = serde_json::to_string(&out_tr_a.payload.messages[0]).unwrap();
    assert!(msg0_json.contains("Custom team style guide only."));
    assert!(!msg0_json.contains("# Session-specific guidance"));
    assert!(!msg0_json.contains("x-anthropic-billing-header"));

    // `tool_use` key order: type, id, name, input, caller; `tool_result` key order: tool_use_id, type, content
    let asst_raw = serde_json::to_string(&out_tr_a.payload.messages[1]["content"][1]).unwrap();
    let tr_raw = serde_json::to_string(&out_tr_a.payload.messages[2]["content"][0]).unwrap();
    let tu_keys = extract_top_level_json_keys(&asst_raw);
    let tr_keys = extract_top_level_json_keys(&tr_raw);
    assert_eq!(tu_keys, vec!["type", "id", "name", "input", "caller"]);
    assert_eq!(tr_keys, vec!["tool_use_id", "type", "content"]);

    // 2. Compare Turn 1 -> ToolResult continuation -> Prompt 2 prompt_id, prev-tool-durations latch, & sandy-plover!
    // Also verify adaptive thinking preserves thinking/betas across normal bare tool_use turns
    // (eliminating 17<->13 beta oscillation), while an explicit unsigned thinking block or
    // fixed-budget `enabled` thinking without signed history strips thinking + thinking betas atomically.
    let make_turn = |with_prompt2: bool, unsigned_asst: bool| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-haiku-5-5",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "Turn 1 text"));
        if !unsigned_asst {
            req.items.push(FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("t".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        None,
                        "sig_ok_1234567890123456789012345",
                    )),
                    sealed: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            });
        }
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_1".to_owned(),
                name: "mcp__ext__bash".to_owned(),
                args_json: "{}".to_owned(),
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
                call_id: "toolu_1".to_owned(),
                tool_name: Some("mcp__ext__bash".to_owned()),
                output_text: "ok".to_owned(),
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
        if with_prompt2 {
            req.items.push(FlatItem::assistant_text(3, "Done."));
            req.items.push(FlatItem::user_text(4, "Prompt 2 text"));
        }
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    let mut req_t1 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-haiku-5-5",
        true,
    ));
    req_t1.items.push(FlatItem::user_text(0, "Turn 1 text"));
    req_t1.after_parse();
    let draft_t1 = AttemptDraft::from_shared(Arc::new(req_t1));
    let draft_t2 = make_turn(false, false);
    let draft_p2 = make_turn(true, false);
    let draft_adaptive_bare_tool = make_turn(false, true);
    let mut req_enabled_unsigned = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-5-20250929",
        true,
    ));
    req_enabled_unsigned.params.thinking = gateway_ir::ThinkingMode::Enabled {
        budget_tokens: Some(4096),
        display: None,
    };
    req_enabled_unsigned
        .items
        .push(FlatItem::user_text(0, "Turn 1 text"));
    req_enabled_unsigned.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_1".to_owned(),
            name: "mcp__ext__bash".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_enabled_unsigned.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "toolu_1".to_owned(),
            tool_name: Some("mcp__ext__bash".to_owned()),
            output_text: "ok".to_owned(),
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
    req_enabled_unsigned.after_parse();
    let draft_unsigned = AttemptDraft::from_shared(Arc::new(req_enabled_unsigned));

    let clean_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-h");
    let out_t1 = CcNativeBuilder.fill(&draft_t1, &clean_ctx).unwrap();
    let out_t2 = CcNativeBuilder.fill(&draft_t2, &clean_ctx).unwrap();
    let out_p2 = CcNativeBuilder.fill(&draft_p2, &clean_ctx).unwrap();
    let out_adaptive_bare = CcNativeBuilder
        .fill(&draft_adaptive_bare_tool, &clean_ctx)
        .unwrap();
    let out_unsigned = CcNativeBuilder.fill(&draft_unsigned, &clean_ctx).unwrap();

    assert_eq!(out_t1.payload.max_tokens, 128_000);
    // `prompt_id` stays identical across ToolResult continuation & rotates on Prompt 2!
    assert_eq!(
        out_t1.headers.get("x-claude-code-prompt-id").unwrap(),
        out_t2.headers.get("x-claude-code-prompt-id").unwrap()
    );
    assert_ne!(
        out_t2.headers.get("x-claude-code-prompt-id").unwrap(),
        out_p2.headers.get("x-claude-code-prompt-id").unwrap()
    );
    // Prompt 2 omits `prev-tool-durations` (latch bug fixed!) while keeping cumulative `sandy-plover`!
    assert!(
        out_t2
            .headers
            .get("x-claude-code-prev-tool-durations")
            .is_some()
    );
    assert!(
        out_p2
            .headers
            .get("x-claude-code-prev-tool-durations")
            .is_none()
    );
    assert_eq!(
        out_p2.headers.get("x-claude-code-sandy-plover").unwrap(),
        r#"[{"name":"mcp__ext__bash","mcp":true}]"#
    );
    // Adaptive model with bare `tool_use` (normal Claude adaptive skip) MUST preserve adaptive thinking + thinking betas!
    assert_eq!(
        out_adaptive_bare
            .payload
            .thinking
            .as_ref()
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str),
        Some("adaptive"),
    );
    let adaptive_betas = out_adaptive_bare
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(adaptive_betas.contains("interleaved-thinking-"));
    // Non-adaptive `enabled` unsigned open loop STILL strips thinking -> `None` AND strips `thinking-*` & `interleaved-thinking-*` betas atomically!
    assert!(out_unsigned.payload.thinking.is_none());
    // Adaptive model with an empty-signature Anthropic Thinking block MUST STILL strip thinking (prevents upstream 400).
    let mut req_empty_sig = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req_empty_sig.params.thinking = gateway_ir::ThinkingMode::Adaptive { display: None };
    req_empty_sig.items.push(FlatItem::user_text(0, "Turn 1"));
    req_empty_sig.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("empty sig".to_owned()),
            signature: Some(VendorSignature::new(VendorProto::Anthropic, None, "   ")),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_empty_sig.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_empty".to_owned(),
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
    req_empty_sig.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "toolu_empty".to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "ok".to_owned(),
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
    req_empty_sig.after_parse();
    let out_empty_sig = CcNativeBuilder
        .fill(
            &AttemptDraft::from_shared(Arc::new(req_empty_sig)),
            &clean_ctx,
        )
        .unwrap();
    assert!(
        out_empty_sig.payload.thinking.is_none(),
        "empty raw_signature on Anthropic Thinking block must disable thinking even on adaptive models"
    );
    let unsigned_betas = out_unsigned
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(!unsigned_betas.contains("thinking-"));
    assert!(!unsigned_betas.contains("interleaved-thinking-"));

    // 3. Stage 3 CRAG wire parity: caller `prompt_id` & `agent_id` MUST NOT leak onto CRAG slots —
    //    always generates fresh slot-isolated `x-claude-code-prompt-id`, emits `main`/`main`,
    //    omits `x-claude-code-agent-id`, and preserves `"auto"` baseline `32000`.
    let custom_pid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let mut req_agent =
        NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Anthropic, "auto", true));
    req_agent.params.max_tokens = Some(512);
    req_agent.items.push(FlatItem::user_text(0, "Subtask"));
    req_agent
        .passthrough
        .extra_fields
        .insert("inbound_cc_prompt_id".to_owned(), json!(custom_pid));
    req_agent
        .passthrough
        .extra_fields
        .insert("inbound_cc_agent_id".to_owned(), json!("ag-99"));
    req_agent.after_parse();
    let out_agent = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_agent)), &clean_ctx)
        .unwrap();
    assert_eq!(out_agent.payload.max_tokens, 32_000);
    assert_ne!(
        out_agent.headers.get("x-claude-code-prompt-id").unwrap(),
        custom_pid
    );
    assert_eq!(
        out_agent.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    assert_eq!(
        out_agent
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "main"
    );
    assert!(out_agent.headers.get("x-claude-code-agent-id").is_none());
}

pub(super) fn cc_2_1_337_p3_subagent_wire_parse_and_rebuild_preserves_subagent_telemetry() {
    use gateway_proto::inbound::{compute_claude_code_cch, project_billing_fields};
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let session_id = "951d25f7-d9ef-43bb-b55f-cdae61a4ad90";
    let device_id = "b".repeat(64);
    let prompt = "Reply with SUBAGENT_OK";
    let fp3 = compute_fingerprint_from_text_utf16(prompt, "2.1.337");
    let placeholder = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 128000,
        "stream": true,
        "system": [
            {
                "type": "text",
                "text": format!(
                    "x-anthropic-billing-header: cc_version=2.1.337.{fp3}; cc_entrypoint=cli; cch=00000; cc_is_subagent=true;"
                )
            },
            {
                "type": "text",
                "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
                "cache_control": { "type": "ephemeral" }
            },
            {
                "type": "text",
                "text": "You are a file search specialist for Claude Code, Anthropic's official CLI for Claude.",
                "cache_control": { "type": "ephemeral" }
            }
        ],
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "Skill", "input_schema": { "type": "object" } },
            { "name": "DeferredToolPlaceholder", "input_schema": { "type": "object" } },
            { "name": "ToolSearch", "input_schema": { "type": "object" } }
        ],
        "metadata": {
            "user_id": json!({
                "device_id": device_id,
                "account_uuid": "11111111-1111-4111-8111-111111111111",
                "session_id": session_id,
            })
            .to_string()
        },
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "<system-reminder>\nAttribution line\n</system-reminder>\n" },
                    { "type": "text", "text": prompt }
                ]
            },
            {
                "role": "system",
                "content": [
                    { "type": "text", "text": "# Environment\n - Primary working directory: /tmp/work\n - Platform: linux\n - Shell: bash", "cache_control": { "type": "ephemeral" } }
                ],
                "output_config": { "effort": "medium" }
            }
        ]
    })
    .to_string();
    let cch = compute_claude_code_cch(project_billing_fields(&placeholder).as_bytes());
    let sealed_raw = placeholder.replacen("cch=00000;", &format!("cch={cch};"), 1);

    // P3 inbound omits BOTH `x-claude-1p-request-class` AND `x-claude-code-request-class`,
    // providing only `x-claude-code-agent-id` + `x-claude-code-agent-type`.
    let mut headers = HeaderMap::new();
    headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.337 (external, cli)"),
    );
    headers.insert("x-app", HeaderValue::from_static("cli"));
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    headers.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    headers.insert("x-stainless-lang", HeaderValue::from_static("js"));
    headers.insert("x-stainless-os", HeaderValue::from_static("Linux"));
    headers.insert("x-stainless-arch", HeaderValue::from_static("x64"));
    headers.insert("x-stainless-runtime", HeaderValue::from_static("node"));
    headers.insert(
        "x-stainless-runtime-version",
        HeaderValue::from_static("v26.12.1"),
    );
    headers.insert(
        "x-stainless-package-version",
        HeaderValue::from_static("0.128.0"),
    );
    headers.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    headers.insert("x-stainless-timeout", HeaderValue::from_static("600"));
    headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static(session_id),
    );
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219"),
    );
    headers.insert(
        "x-claude-code-agent-id",
        HeaderValue::from_static("a91e6135f617a1341"),
    );
    headers.insert(
        "x-claude-code-agent-type",
        HeaderValue::from_static("Explore"),
    );

    let mut parsed = AnthropicWireParser
        .parse(sealed_raw.as_bytes(), &headers)
        .unwrap();
    assert!(
        parsed.facts.client_origin.is_verified_official_cc(),
        "P3 subagent without Edit or request-class headers must verify as official CC, got {:?}",
        parsed.facts.client_origin
    );
    parsed.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(parsed));

    // 1. Stage 3 CRAG wire parity: custom subagents (`Explore`) run as standard `main`/`main`
    //    with `builtin_task_kind: None` — caller `agent-id`/`agent-type`/`cc_is_subagent=true`
    //    do NOT leak to CRAG, while `first_user_prefix` and #4195 cache-breakpoint invariants hold.
    let crag_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-p3");
    let crag_out = CcNativeBuilder
        .fill_with_options(&draft, &crag_ctx, &CcNativeBuildOptions::default())
        .unwrap();
    assert_eq!(
        crag_out.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    assert_eq!(
        crag_out.headers.get("x-claude-code-request-class").unwrap(),
        "main"
    );
    assert!(crag_out.headers.get("x-claude-code-agent-id").is_none());
    assert!(crag_out.headers.get("x-claude-code-agent-type").is_none());
    assert!(
        crag_out
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("builtin_task_kind"))
            .is_none()
    );
    assert_eq!(
        crag_out
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("first_user_prefix"))
            .and_then(Value::as_str),
        Some("Reply with SUBAGENT_OK")
    );
    // P3 Turn 1 CRAG UDS: Scheme A (#4195) omits the static breakpoint on relocated
    // `system[2]` (`blocks[0]`), while Invariant 2 carries stripped `messages[1]`
    // `# Environment`'s breakpoint backward onto `messages[0]`'s tail block so total
    // `messages[0]` breakpoints remains 1 (no double-stamping, leaving budget for CRAG).
    let crag_msg0_blocks = crag_out.payload.messages[0]["content"].as_array().unwrap();
    let crag_msg0_ccs: usize = crag_msg0_blocks
        .iter()
        .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
        .count();
    assert_eq!(
        crag_msg0_ccs, 1,
        "messages[0] keeps exactly 1 breakpoint without double-stamping: {crag_msg0_blocks:?}"
    );
    assert!(
        crag_msg0_blocks[0].get("cache_control").is_none(),
        "Scheme A (#4195): relocated system[2] must not carry a static head breakpoint"
    );
    assert!(
        crag_msg0_blocks
            .last()
            .unwrap()
            .get("cache_control")
            .is_some(),
        "Invariant 2 (#4195): stripped messages[1] # Environment breakpoint carries back to messages[0] tail"
    );
    assert!(
        is_pure_control_wire_msg(&crag_out.payload.messages[1]),
        "messages[1] remains pure-control awaiting CRAG # Environment injection"
    );

    // 2. Fixed-system mode also omits `cc_is_subagent=true;` on `system[0]`.
    let fixed_opts = CcNativeBuildOptions {
        emit_fixed_system_on_crag: true,
        ..CcNativeBuildOptions::default()
    };
    let fixed_out = CcNativeBuilder
        .fill_with_options(&draft, &crag_ctx, &fixed_opts)
        .unwrap();
    let sys0 = fixed_out.payload.system.as_ref().unwrap()[0]["text"]
        .as_str()
        .unwrap();
    assert!(!sys0.contains("cc_is_subagent=true;"), "sys0={sys0}");
}

pub(super) fn transport_envelope_caps_huge_first_user_prefix_to_32_utf16_units() {
    // Regression test for ph24 P0 (`SHM actor channel unavailable`): a 200 KiB first user
    // prompt must NEVER be copied verbatim into `transport_envelope.first_user_prefix`, which
    // would inflate CRAG's `DataKind::RequestHead` frame beyond `MAX_DATA_PAYLOAD_BYTES` (128 KiB).
    let huge_prompt = format!("Hello🚀World! {}", "x".repeat(200_000));
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1024,
        "stream": true,
        "messages": [{"role": "user", "content": [{"type": "text", "text": huge_prompt}]}]
    });
    let raw = serde_json::to_vec(&body).unwrap();
    let headers = HeaderMap::new();
    use gateway_proto::wire::InboundParser;
    let mut parsed = gateway_proto::wire::anthropic::AnthropicWireParser
        .parse(&raw, &headers)
        .unwrap();
    parsed.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(parsed));
    let crag_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-cap");
    let out = CcNativeBuilder
        .fill_with_options(&draft, &crag_ctx, &CcNativeBuildOptions::default())
        .unwrap();
    let env_prefix = out
        .transport_envelope
        .as_ref()
        .and_then(|e| e.get("first_user_prefix"))
        .and_then(Value::as_str)
        .expect("first_user_prefix present");
    let utf16_len: usize = env_prefix.chars().map(char::len_utf16).sum();
    assert!(
        utf16_len <= 32,
        "first_user_prefix must be capped to <=32 UTF-16 units, got {utf16_len} ({} bytes)",
        env_prefix.len()
    );
    assert!(env_prefix.starts_with("Hello🚀World! x"));
    assert_eq!(
        compute_fingerprint_from_text_utf16(&huge_prompt, "2.1.337"),
        compute_fingerprint_from_text_utf16(env_prefix, "2.1.337"),
        "capped prefix must preserve identical fp3 hash"
    );
}

pub(super) fn cc_native_builder_chains_previous_message_id_and_resets_on_slot_switch() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.items = vec![FlatItem::user_text(0, "resume")];
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));

    let mut ctx_resume = SlotContext::new(TargetChannel::CcNativeCrag, "vm-1");
    ctx_resume.previous_message_id = Some("msg_turn1_abc".to_owned());
    let out_resume = CcNativeBuilder
        .fill_with_options(&draft, &ctx_resume, &CcNativeBuildOptions::default())
        .unwrap();
    assert_eq!(
        out_resume.payload.diagnostics,
        Some(json!({ "previous_message_id": "msg_turn1_abc" }))
    );

    let mut ctx_switched = ctx_resume.clone();
    ctx_switched.slot_switched = true;
    let out_switched = CcNativeBuilder
        .fill_with_options(&draft, &ctx_switched, &CcNativeBuildOptions::default())
        .unwrap();
    assert_eq!(
        out_switched.payload.diagnostics,
        Some(json!({ "previous_message_id": null }))
    );
}

pub(super) fn cc_native_transport_envelope_propagates_real_caller_cwd_and_never_forges_tmp_workspace()
 {
    // 1. Caller facts travel with the user, with the validated PWD also on the envelope.
    let mut req_with_pwd = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req_with_pwd.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: "# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /Users/alice/real-repo/\n - Platform: darwin".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req_with_pwd
        .items
        .push(FlatItem::user_text(0, "inspect repo"));
    req_with_pwd.after_parse();

    let draft_with_pwd = AttemptDraft::from_shared(Arc::new(req_with_pwd));
    let ctx_kvm = SlotContext::new(TargetChannel::CcNativeCrag, "vm-kvm-1");
    let mut conflict = draft_with_pwd.clone();
    conflict.directives_mut()[0]
        .text
        .push_str("\n - OS Version: Darwin 25 - Timezone: Europe/Berlin - Language: de-DE\n - Timezone: Europe/Berlin\n - Language: de-DE");
    conflict
        .directives_mut()
        .push(SystemDirective::custom_leading(
            "<env>\nTime zone: Europe/Berlin\nLocale: de-DE\nShell: zsh\n</env>\nLanguage: Rust",
        ));
    let mut sections = CcPromptSectionsConfig::from_routing_compat(
        &json!({
            "compatibility": {
                "persona_timezone_presets": {"official_full": true},
                "persona_locale_presets": {"official_full": true}
            }
        }),
        "official_full",
    );
    sections.environment.timezone_value = Some("Asia/Tokyo".into());
    sections.environment.locale_value = Some("ja-JP".into());
    let configured = CcNativeBuilder
        .fill_with_options(
            &conflict,
            &ctx_kvm,
            &CcNativeBuildOptions {
                prompt_sections: Some(sections.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let text = serde_json::to_string(&configured.payload.messages).unwrap();
    assert!(!text.contains("Europe/Berlin") && !text.contains("de-DE"));
    assert!(text.contains("Language: Rust"));
    // Cross-OS caller `# Environment` MUST NOT be injected into `messages[0]`;
    // CRAG owns the single slot-aligned `# Environment` (5.x `messages[1]` / 4.x `system[3]`).
    assert!(!text.contains("# Environment"));
    assert!(!text.contains("Platform: darwin"));
    assert!(!text.contains("OS Version: Darwin 25"));
    let configured_env = &configured.transport_envelope.as_ref().unwrap()["crag_prompt_spec"]["sections"]
        ["environment"];
    assert_eq!(configured_env["enabled"], true);
    assert_eq!(configured_env["timezone"], true);
    assert_eq!(configured_env["locale"], true);
    assert_eq!(configured_env["timezone_value"], "Asia/Tokyo");
    assert_eq!(configured_env["locale_value"], "ja-JP");
    assert_eq!(configured_env["cwd"], "/Users/alice/real-repo");
    assert!(configured_env.get("slot_defaults").is_none());

    sections.environment.timezone = false;
    sections.environment.locale_value = None;
    let partial = CcNativeBuilder
        .fill_with_options(
            &conflict,
            &ctx_kvm,
            &CcNativeBuildOptions {
                prompt_sections: Some(sections),
                ..Default::default()
            },
        )
        .unwrap();
    let text = serde_json::to_string(&partial.payload.messages).unwrap();
    assert!(!text.contains("Timezone:") && !text.contains("de-DE"));
    let partial_env = &partial.transport_envelope.as_ref().unwrap()["crag_prompt_spec"]["sections"]
        ["environment"];
    assert_eq!(partial_env["enabled"], true);
    assert_eq!(partial_env["timezone"], false);
    assert_eq!(partial_env["locale"], true);
    assert!(partial_env["locale_value"].is_null());
    assert!(partial_env.get("slot_defaults").is_none());

    let out_with_pwd = CcNativeBuilder
        .fill_with_options(&draft_with_pwd, &ctx_kvm, &CcNativeBuildOptions::default())
        .unwrap();
    let env_with_pwd = out_with_pwd.transport_envelope.as_ref().unwrap();
    assert_eq!(env_with_pwd["caller_cwd"], "/Users/alice/real-repo");
    assert!(env_with_pwd.get("virtual_cwd").is_none());
    let messages = serde_json::to_string(&out_with_pwd.payload.messages).unwrap();
    assert!(!messages.contains("# Environment"));
    assert!(!messages.contains("Platform: darwin"));
    assert_eq!(
        env_with_pwd["crag_prompt_spec"]["sections"]["environment"]["enabled"],
        true
    );
    assert_eq!(
        env_with_pwd["crag_prompt_spec"]["sections"]["environment"]["cwd"],
        "/Users/alice/real-repo"
    );
    assert!(
        env_with_pwd["crag_prompt_spec"]["sections"]["environment"]
            .get("slot_defaults")
            .is_none()
    );
    // vm2api#4806: no client memory dir is forwarded unless the sanitizer set one (new workers
    // only), and a set one travels verbatim, independent of `environment.enabled`.
    assert!(
        env_with_pwd["crag_prompt_spec"]["sections"]["environment"]
            .get("memory_dir")
            .is_none()
    );
    let client_mem = "/home/localuser/.claude/projects/-home-localuser-demo-project/memory";
    let mut with_mem = draft_with_pwd.clone();
    with_mem.outbound_client_memory_dir = Some(client_mem.to_owned());
    for sections in [None, Some(CcPromptSectionsConfig::default())] {
        let out = CcNativeBuilder
            .fill_with_options(
                &with_mem,
                &ctx_kvm,
                &CcNativeBuildOptions {
                    prompt_sections: sections,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            out.transport_envelope.as_ref().unwrap()["crag_prompt_spec"]["sections"]["environment"]
                ["memory_dir"],
            client_mem
        );
    }

    // `PWD=` inside stripped `# Environment` is recovered into `caller_cwd` + `sections.environment.cwd`
    // while internal probe paths (`/run/kin/work`) are rejected.
    for (facts, expected_cwd) in [
        ("PWD=C:\\Projects\\example", Some("C:\\Projects\\example")),
        ("PWD=/run/kin/work", None),
        ("Platform: darwin\nShell: zsh\nOS Version: Darwin 25", None),
    ] {
        let mut draft = draft_with_pwd.clone();
        draft.directives_mut()[0].text = format!("# Environment\n{facts}\nTOKEN=private");
        let out = CcNativeBuilder
            .fill_with_options(&draft, &ctx_kvm, &CcNativeBuildOptions::default())
            .unwrap();
        let env = out.transport_envelope.as_ref().unwrap();
        assert_eq!(env.get("caller_cwd").and_then(Value::as_str), expected_cwd);
        assert_eq!(
            env["crag_prompt_spec"]["sections"]["environment"]
                .get("cwd")
                .and_then(Value::as_str),
            expected_cwd
        );
        let msg_text = serde_json::to_string(&out.payload.messages).unwrap();
        assert!(!msg_text.contains("private"));
        assert!(!msg_text.contains("Platform: darwin"));
        assert!(!msg_text.contains("/run/kin/work"));
    }

    // 2. Request with NO `pwd` (both `virtual_cwd == None` and `virtual_cwd == Some(...)`):
    //    omits `caller_cwd`, `virtual_cwd`, and `sections.environment.cwd`; NEVER emits `/tmp/workspace`!
    let mut req_no_pwd = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req_no_pwd.items.push(FlatItem::user_text(0, "hello"));
    req_no_pwd.after_parse();

    let mut draft_no_pwd = AttemptDraft::from_shared(Arc::new(req_no_pwd));
    draft_no_pwd.caller_cwd_resolved = true;
    draft_no_pwd.outbound_caller_cwd = None;

    for vcwd in [None, Some("/workspace/slot-1".to_owned())] {
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-nopwd");
        ctx.virtual_cwd = vcwd;
        let out = CcNativeBuilder
            .fill_with_options(&draft_no_pwd, &ctx, &CcNativeBuildOptions::default())
            .unwrap();
        let env = out.transport_envelope.as_ref().unwrap();
        assert!(
            env.get("caller_cwd").is_none(),
            "must omit caller_cwd when user sent no pwd: {env}"
        );
        assert!(
            env.get("virtual_cwd").is_none(),
            "must omit virtual_cwd when user sent no pwd: {env}"
        );
        assert!(
            env["crag_prompt_spec"]["sections"]["environment"]
                .get("cwd")
                .is_none(),
            "must omit prompt_spec.sections.environment.cwd when user sent no pwd"
        );
        assert!(
            !serde_json::to_string(env)
                .unwrap()
                .contains("/tmp/workspace"),
            "must never forge /tmp/workspace in transport_envelope"
        );
    }

    // 3. The local fixed template (`emit_fixed_system_on_crag: true`, e.g. http_mock / legacy count_tokens)
    //    preserves `# Memory` and `# Context management` while never leaking `/run/kin/work`.
    let out_local = CcNativeBuilder
        .fill_with_options(
            &draft_no_pwd,
            &ctx_kvm,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                ..Default::default()
            },
        )
        .unwrap();
    let sys_str = serde_json::to_string(&out_local.payload.system).unwrap();
    assert!(sys_str.contains("# Memory"));
    assert!(sys_str.contains("# Context management"));
    assert!(!sys_str.contains("/run/kin/work"));
    assert!(
        out_local
            .transport_envelope
            .as_ref()
            .unwrap()
            .get("caller_cwd")
            .is_none()
    );
}

pub(super) fn cc_native_auxiliary_reuses_main_session_uuid_while_preserving_isolation_and_failover()
{
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
    let caller_sess = "7f070a86-5062-42c7-9f2f-e63f9ecf2091";
    let acct_a = "b377e96c-6bea-4480-a13e-b0d8a101927d";
    let acct_b = "c488f07d-7cfb-4591-b24f-c1e9b212038e";

    let mut ctx_a = SlotContext::new(TargetChannel::CcNativeCrag, "acc-a");
    ctx_a.account_id = acct_a.into();
    let opts_a = CcNativeBuildOptions {
        outbound_session_mode: Some("rebuild".to_owned()),
        outbound_epoch: Some(format!("vm:acc-a:{acct_a}")),
        ..CcNativeBuildOptions::default()
    };

    let mut main_hdrs = HeaderMap::new();
    main_hdrs.insert("x-claude-code-session-id", caller_sess.parse().unwrap());
    let raw_main = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "messages": [{"role": "user", "content": "main turn"}]
    }))
    .unwrap();
    let mut p_main = AnthropicWireParser.parse(&raw_main, &main_hdrs).unwrap();
    p_main.after_parse();
    let out_main = CcNativeBuilder
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(p_main)),
            &ctx_a,
            &opts_a,
        )
        .unwrap();

    let mut aux_hdrs = HeaderMap::new();
    aux_hdrs.insert("x-claude-code-session-id", caller_sess.parse().unwrap());
    aux_hdrs.insert("x-claude-code-request-class", "auxiliary".parse().unwrap());
    aux_hdrs.insert(
        "x-claude-1p-request-class",
        "summary-extraction".parse().unwrap(),
    );
    let raw_aux = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 64,
        "system": [{"type": "text", "text": "Generate a short kebab-case name (2-4 words) for this session. Return JSON with a \"name\" field."}],
        "messages": [{"role": "user", "content": "Summarize title"}]
    }))
    .unwrap();
    let mut p_aux = AnthropicWireParser.parse(&raw_aux, &aux_hdrs).unwrap();
    p_aux.after_parse();
    let out_aux = CcNativeBuilder
        .fill_with_options(&AttemptDraft::from_shared(Arc::new(p_aux)), &ctx_a, &opts_a)
        .unwrap();
    assert_eq!(
        out_aux.headers.get("x-claude-code-request-class").unwrap(),
        "auxiliary"
    );
    assert_eq!(
        out_aux.headers.get("x-claude-1p-request-class").unwrap(),
        "summary-extraction"
    );

    let main_sid = out_main
        .headers
        .get("x-claude-code-session-id")
        .unwrap()
        .to_str()
        .unwrap();
    let aux_sid = out_aux
        .headers
        .get("x-claude-code-session-id")
        .unwrap()
        .to_str()
        .unwrap();
    assert_ne!(
        main_sid, caller_sess,
        "rebuild must still rewrite caller session"
    );
    assert_eq!(
        aux_sid, main_sid,
        "auxiliary on the same pinned slot must reuse main session UUID"
    );

    // Concurrent independent session on the same slot stays isolated.
    let mut other_hdrs = HeaderMap::new();
    other_hdrs.insert(
        "x-claude-code-session-id",
        "11111111-2222-4333-8444-555555555555".parse().unwrap(),
    );
    let mut p_other = AnthropicWireParser.parse(&raw_main, &other_hdrs).unwrap();
    p_other.after_parse();
    let out_other = CcNativeBuilder
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(p_other)),
            &ctx_a,
            &opts_a,
        )
        .unwrap();
    assert_ne!(
        out_other.headers.get("x-claude-code-session-id").unwrap(),
        main_sid
    );

    // Slot switch (`acc-a -> acc-b`) mints a fresh session UUID.
    let mut ctx_b = SlotContext::new(TargetChannel::CcNativeCrag, "acc-b");
    ctx_b.account_id = acct_b.into();
    ctx_b.slot_switched = true;
    let opts_b = CcNativeBuildOptions {
        outbound_session_mode: Some("rebuild".to_owned()),
        outbound_epoch: Some(format!("vm:acc-b:{acct_b}")),
        ..CcNativeBuildOptions::default()
    };
    let mut p_sw = AnthropicWireParser.parse(&raw_main, &main_hdrs).unwrap();
    p_sw.after_parse();
    let out_sw = CcNativeBuilder
        .fill_with_options(&AttemptDraft::from_shared(Arc::new(p_sw)), &ctx_b, &opts_b)
        .unwrap();
    assert_ne!(
        out_sw.headers.get("x-claude-code-session-id").unwrap(),
        main_sid
    );
}
