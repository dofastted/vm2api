use super::*;
use compact_str::CompactString;
use gateway_ir::{
    DirectiveRole, FlatStreamEvent, FlatToolDef, NormalizedFlatRequest, OfficialHarnessKind,
    ReminderWrapper, RoutingFacts, SystemDirective, TargetChannel, TurnControls, VendorSignature,
    WireProtocol,
};
use serde_json::json;
use std::sync::Arc;

fn advisor_opaque_item(turn_index: u32, payload: Value) -> FlatItem {
    FlatItem {
        turn_index,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload,
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    }
}

fn advisor_pair(turn: u32, id: &str, content: Value) -> [FlatItem; 2] {
    [
        advisor_opaque_item(
            turn,
            json!({"type": "server_tool_use", "id": id, "name": "advisor", "input": {}}),
        ),
        advisor_opaque_item(
            turn,
            json!({"type": "advisor_tool_result", "tool_use_id": id, "content": content}),
        ),
    ]
}

fn advisor_payload_types(draft: &AttemptDraft) -> Vec<String> {
    draft
        .items()
        .iter()
        .map(|it| match &it.block {
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque { payload, .. }),
                ..
            } => format!(
                "{}:{}",
                payload["type"].as_str().unwrap_or(""),
                payload
                    .get("id")
                    .or_else(|| payload.get("tool_use_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            FlatBlock::Text { text, .. } => format!("text:{text}"),
            _ => "other".to_owned(),
        })
        .collect()
}

#[test]
fn advisor_history_same_account_kept_foreign_or_unknown_after_switch_stripped_in_pairs() {
    let enc_a = "enc_adv_sanitize_owner_a_0001";
    gateway_proto::wire::anthropic::record_advisor_encrypted_content_owner(enc_a, "acct-a");
    let enc_unknown = "enc_adv_sanitize_unknown_0001";
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "plan"));
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_owned",
        json!({"type": "advisor_redacted_result", "encrypted_content": enc_a}),
    ));
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_unknown",
        json!({"type": "advisor_redacted_result", "encrypted_content": enc_unknown}),
    ));
    req.items.push(FlatItem::assistant_text(1, "KEEP_TEXT"));
    req.items.push(FlatItem::user_text(2, "next"));
    req.after_parse();
    let shared = Arc::new(req);
    // Default config has `preserve_thinking_signatures == false` and
    // `preserve_thinking_signatures_on_switch == false`: neither default nor explicit `false`
    // strips advisor blobs.
    assert!(!AnthropicSanitizerConfig::default().preserve_thinking_signatures);
    assert!(!AnthropicSanitizerConfig::default().preserve_thinking_signatures_on_switch);

    for channel in [
        TargetChannel::CcNativeCrag,
        TargetChannel::CcNativeShm,
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
    ] {
        // Same account, no switch: owned + unknown-lineage history are both replayed intact.
        let mut ctx = SlotContext::new(channel, "slot-adv");
        ctx.account_id = "acct-a".into();
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
        let kinds = advisor_payload_types(&draft);
        assert_eq!(
            kinds
                .iter()
                .filter(|k| k.starts_with("advisor_tool_result"))
                .count(),
            2,
            "{channel:?} same-account advisor history must be kept: {kinds:?}"
        );
        assert!(!advisor_history_needs_strip(&draft, &ctx));

        // Same account after purify: own blob kept, unknown-lineage pair stripped.
        ctx.session_purified = true;
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
        let kinds = advisor_payload_types(&draft);
        assert!(kinds.iter().any(|k| k.ends_with("srvtoolu_owned")));
        assert!(
            !kinds.iter().any(|k| k.ends_with("srvtoolu_unknown")),
            "{channel:?} unknown-lineage pair must be stripped after purify: {kinds:?}"
        );

        // Switched to another account: both pairs stripped, same-turn text kept, roles intact.
        let mut ctx_b = SlotContext::new(channel, "slot-adv-b");
        ctx_b.account_id = "acct-b".into();
        ctx_b.slot_switched = true;
        assert!(advisor_history_needs_strip(
            &AttemptDraft::from_shared(Arc::clone(&shared)),
            &ctx_b
        ));
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx_b).unwrap();
        let kinds = advisor_payload_types(&draft);
        assert!(
            !kinds.iter().any(|k| k.contains("srvtoolu_")),
            "{channel:?} foreign advisor pairs must be stripped: {kinds:?}"
        );
        assert!(kinds.iter().any(|k| k == "text:KEEP_TEXT"));

        // Known foreign owner is stripped even without a switch.
        let mut ctx_c = SlotContext::new(channel, "slot-adv-c");
        ctx_c.account_id = "acct-c".into();
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx_c).unwrap();
        let kinds = advisor_payload_types(&draft);
        assert!(!kinds.iter().any(|k| k.ends_with("srvtoolu_owned")));
        assert!(kinds.iter().any(|k| k.ends_with("srvtoolu_unknown")));
    }
}

#[test]
fn advisor_history_forced_invalid_malformed_and_orphan_blocks_are_cleaned() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "plan"));
    // Well-formed: plain result + error result.
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_plain",
        json!({"type": "advisor_result", "text": "ok"}),
    ));
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_err",
        json!({"type": "advisor_tool_result_error", "error_code": "overloaded"}),
    ));
    // Malformed: array content, missing encrypted_content, empty error_code, unknown type.
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_array",
        json!([{"type": "advisor_result", "text": "x"}]),
    ));
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_noenc",
        json!({"type": "advisor_redacted_result"}),
    ));
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_noerr",
        json!({"type": "advisor_tool_result_error", "error_code": ""}),
    ));
    req.items.extend(advisor_pair(
        1,
        "srvtoolu_weird",
        json!({"type": "advisor_mystery"}),
    ));
    // Orphan result (no server_tool_use) and orphan server_tool_use (no result).
    req.items.push(advisor_opaque_item(
        1,
        json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_orphan_res",
            "content": {"type": "advisor_result", "text": "orphan"}}),
    ));
    req.items.push(advisor_opaque_item(
        1,
        json!({"type": "server_tool_use", "id": "srvtoolu_orphan_use", "name": "advisor", "input": {}}),
    ));
    req.items.push(FlatItem::assistant_text(1, "KEEP_TEXT"));
    // Assistant turn holding ONLY an invalidated advisor pair.
    req.items.push(FlatItem::user_text(2, "next"));
    let enc_bad = "enc_adv_marked_invalid_0001";
    gateway_proto::wire::anthropic::record_advisor_encrypted_content_owner(enc_bad, "acct-a");
    gateway_proto::wire::anthropic::mark_advisor_encrypted_content_invalid(enc_bad);
    req.items.extend(advisor_pair(
        3,
        "srvtoolu_invalid",
        json!({"type": "advisor_redacted_result", "encrypted_content": enc_bad}),
    ));
    req.items.push(FlatItem::user_text(4, "last"));
    req.after_parse();
    let shared = Arc::new(req);

    let mut ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "s");
    ctx.account_id = "acct-a".into();
    let mut draft = AttemptDraft::from_shared(Arc::clone(&shared));
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
    let kinds = advisor_payload_types(&draft);
    assert_eq!(
        kinds,
        vec![
            "text:plan",
            "server_tool_use:srvtoolu_plain",
            "advisor_tool_result:srvtoolu_plain",
            "server_tool_use:srvtoolu_err",
            "advisor_tool_result:srvtoolu_err",
            "text:KEEP_TEXT",
            "text:next",
            "text:last",
        ],
    );
    // Emptied assistant turn: surviving items keep a monotonic, role-alternating turn index.
    let turns: Vec<(u32, FlatRole)> = draft
        .items()
        .iter()
        .map(|it| (it.turn_index, it.role))
        .collect();
    assert_eq!(turns.last(), Some(&(2, FlatRole::User)));

    // Forced strip (400 1-shot retry) removes every advisor pair, including well-formed ones.
    ctx.needs_advisor_strip = true;
    let mut draft = AttemptDraft::from_shared(shared);
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
    let kinds = advisor_payload_types(&draft);
    assert_eq!(
        kinds,
        vec!["text:plan", "text:KEEP_TEXT", "text:next", "text:last"]
    );
}

#[test]
fn api_direct_exempts_brand_scrub_and_purify_while_stripping_foreign_sealed_blobs() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "You are ChatGPT, developed by OpenAI.\n# userEmail\nops@corp.internal",
    ));
    req.items.push(FlatItem::user_text(0, "Hello"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("reasoning".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some(CompactString::const_new("gem-1")),
                "gem_sig_123456789012345678901234",
            )),
            sealed: Some(SealedBlob::ResponsesEncryptedContent {
                item_id: Some("rs_1".to_owned()),
                encrypted_content: "enc_blob".to_owned(),
                summary: vec![],
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.tools.push(FlatToolDef::function(
        "get_weather",
        Some("Powered by DeepSeek-R1.".to_owned()),
        json!({"type": "object"}),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "api-ep-1",
    );
    let active_brand_cfg = AnthropicSanitizerConfig {
        enabled: true,
        scrub_third_party_agent_headers: true,
        ..AnthropicSanitizerConfig::default()
    };
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &active_brand_cfg)
        .unwrap();

    // Brand, `# userEmail`, and tool name remain 100% untouched on API-Direct.
    assert!(draft.directives()[0].text.contains("ChatGPT"));
    assert!(draft.directives()[0].text.contains("OpenAI"));
    assert!(draft.directives()[0].text.contains("# userEmail"));
    assert_eq!(draft.tools()[0].name, "get_weather");
    assert_eq!(
        draft.tools()[0].description.as_deref(),
        Some("Powered by DeepSeek-R1.")
    );
    // Foreign Gemini signature, OpenAI Responses encrypted blob, and default-stripped
    // inbound thinking block are sanitized without leaking signatures or sealed blobs.
    match &draft.items()[1].block {
        FlatBlock::Text {
            text, signature, ..
        } => {
            assert_eq!(text, "reasoning");
            assert!(signature.is_none());
        }
        other => panic!("expected degraded Text block, got {other:?}"),
    }
}

#[test]
fn c1_official_cc_passthrough_skips_brand_scrub_but_runs_purify_and_sig_strip_on_slot_switch() {
    let mut facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-5-5", true);
    facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialDirect,
        version: Some(CompactString::const_new("2.1.337")),
    };
    let mut req = NormalizedFlatRequest::new(facts);
    req.directives.push(SystemDirective::custom_leading(
        "You are OpenAI Codex helper in CLAUDE.md.",
    ));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(0),
        wrapper: ReminderWrapper::Plain,
        text: "# Environment\n - Primary working directory: /var/lib/shm-w-1-abcdef12/work\n\n# userEmail\nold-slot@example.com\n\n# Today\n2026-12-06".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(
        0,
        "User markdown from /var/shm-w-2-deadbeef/log:\n# userEmail\nkeep-me-in-user-prose@example.com",
    ));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("prior thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-old")),
                "sig_old_account_12345678901234567890",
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
        block: FlatBlock::ToolCall {
            call_id: "toolu_01AbCdEfGhIjKlMnOpQrStUv".to_owned(),
            name: "Read".to_owned(),
            args_json: r#"{"file_path":"/tmp/test.rs"}"#.to_owned(),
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
            call_id: "toolu_01AbCdEfGhIjKlMnOpQrStUv".to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "fn main() {}".to_owned(),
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
    req.params.thinking = ThinkingMode::Adaptive { display: None };
    req.passthrough.anthropic_diagnostics = Some(json!({"previous_message_id": "msg_old"}));
    req.passthrough
        .extra_fields
        .insert("thread".to_owned(), json!({"id": "thr_old"}));
    req.passthrough
        .extra_fields
        .insert("_kinAccountId".to_owned(), json!("acct-old"));
    req.tools.push(FlatToolDef::function(
        "Read",
        Some("Official CC Read tool.".to_owned()),
        json!({"type": "object"}),
    ));
    req.tools.push(FlatToolDef::function(
        "custom_direct_tool",
        Some("Powered by Gemini.".to_owned()),
        json!({"type": "object"}),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-2");
    ctx.account_id = CompactString::const_new("acct-new");
    ctx.official_passthrough = true;
    ctx.fixed_official = false;
    ctx.slot_switched = true;
    ctx.attempt = 2;

    let active_brand_cfg = AnthropicSanitizerConfig {
        enabled: true,
        scrub_third_party_agent_headers: true,
        ..AnthropicSanitizerConfig::default()
    };
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &active_brand_cfg)
        .unwrap();

    // 1. Official CC passthrough exempts brand scrubbing and preserves official CC builtins (`Read`),
    //    while non-official custom tools (`custom_direct_tool`) still bridge via `mcp__ext__*`.
    assert!(draft.directives()[0].text.contains("OpenAI Codex"));
    assert_eq!(draft.tools()[0].name, "Read");
    assert_eq!(draft.tools()[1].name, "mcp__ext__custom_direct_tool");
    assert_eq!(
        draft
            .id_map
            .to_client_tool_name("mcp__ext__custom_direct_tool"),
        "custom_direct_tool"
    );
    assert_eq!(
        draft.tools()[1].description.as_deref(),
        Some("Powered by Gemini.")
    );

    // 2. C1 + `c09a05fc2`: `slot_switched` purifies stateful handles, `/shm-*`, and system `# userEmail`.
    assert!(draft.passthrough().anthropic_diagnostics.is_none());
    assert!(!draft.passthrough().extra_fields.contains_key("thread"));
    assert!(
        !draft
            .passthrough()
            .extra_fields
            .contains_key("_kinAccountId")
    );
    let env_text = &draft.directives()[1].text;
    assert!(!env_text.contains("old-slot@example.com"));
    assert!(!env_text.contains("shm-w-1"));
    assert!(env_text.contains("/tmp"));

    // 3. Ordinary `user` prose containing `# userEmail` is NEVER deleted even when `/shm-*` is scrubbed!
    match &draft.items()[0].block {
        FlatBlock::Text { text, .. } => {
            assert!(!text.contains("shm-w-2"));
            assert!(text.contains("# userEmail\nkeep-me-in-user-prose@example.com"));
        }
        other => panic!("expected user Text, got {other:?}"),
    }

    // 4. Open tool-call loop lost foreign `acct-old` thinking signature -> open-loop thinking
    //    wiped and `params.thinking` safely downgraded to `Disabled`.
    assert_eq!(draft.params().thinking, ThinkingMode::Disabled);
    assert!(
        !draft
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. }))
    );
}

#[test]
fn c09a05fc2_preserves_pure_output_control_system_directive_when_emptied() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "Hi"));
    // Directive 0: pure `# userEmail` WITHOUT turn controls -> must be dropped when emptied.
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(0),
        wrapper: ReminderWrapper::Plain,
        text: "# userEmail\nleak@slot1.org".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    // Directive 1: `# userEmail` WITH `output_config` -> becomes `is_pure_output_control`, MUST stay!
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(0),
        wrapper: ReminderWrapper::Plain,
        text: "# userEmail\nleak@slot1.org".to_owned(),
        cache_control: None,
        turn_controls: Some(TurnControls {
            output_config: Some(json!({"effort": "high"})),
            clear_at: None,
            cache_control: None,
        }),
    });

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-2");
    ctx.slot_switched = true;

    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    assert_eq!(draft.directives().len(), 1);
    assert!(draft.directives()[0].text.is_empty());
    assert!(
        draft.directives()[0]
            .turn_controls
            .as_ref()
            .unwrap()
            .is_pure_output_control(&draft.directives()[0].text)
    );
}

#[test]
fn third_party_three_track_brand_scrub_protects_code_questions_decimals_and_post_assistant_turns() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "claude-sonnet-5-5",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "You are DeepSeek-R1, developed by 深度求索.\n```python\nmodel = \"deepseek-r1\"\n```\nKeep inline `deepseek-r1` and minimax algorithm and 百度 BD-09 and Codex/Cursor intact.",
    ));
    // Leading injection item before final user text
    let mut leading_ctx = FlatItem::user_text(0, "Current model: 通义千问 Qwen3.");
    leading_ctx.is_system_context = true;
    req.items.push(leading_ctx);
    // Final leading user text: anchored `<system-reminder>` scrubbed, `<environment>` & ordinary user prose untouched
    req.items.push(FlatItem::user_text(
        0,
        "<system-reminder>You are Qwen2.5-Coder.</system-reminder>\n<environment>You are DeepSeek-V3.</environment>\nIs DeepSeek-R1 faster than Qwen3 on Python 3.8? We use 百度地图.",
    ));
    req.items
        .push(FlatItem::assistant_text(1, "Let's benchmark DeepSeek-R1."));
    // Turn 2 (after first Assistant): KV-cache frozen, NEVER mutated for brand replacement!
    req.items.push(FlatItem::user_text(
        2,
        "<system-reminder>You are Kimi K2.</system-reminder>",
    ));
    req.tools.push(FlatToolDef::function(
        "search_docs",
        Some("This assistant is powered by 智谱 GLM5.".to_owned()),
        json!({"type": "object", "properties": {"glm": {"type": "string"}}}),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    let active_brand_cfg = AnthropicSanitizerConfig {
        enabled: true,
        scrub_third_party_agent_headers: true,
        ..AnthropicSanitizerConfig::default()
    };
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &active_brand_cfg)
        .unwrap();

    let sys = &draft.directives()[0].text;
    assert!(!sys.contains("DeepSeek-R1"), "{sys}");
    assert!(!sys.contains("深度求索"), "{sys}");
    assert!(!sys.contains("KIN_REDACT"), "{sys}");
    assert!(
        sys.contains("You are Claude Code Profile-1, developed by Claude Code Profile-2."),
        "{sys}"
    );
    assert!(
        sys.contains("model = \"deepseek-r1\""),
        "fenced code protected: {sys}"
    );
    assert!(
        sys.contains("`deepseek-r1`"),
        "inline code protected: {sys}"
    );
    assert!(sys.contains("minimax algorithm"), "technical guard: {sys}");
    assert!(sys.contains("百度 BD-09"), "technical guard: {sys}");
    assert!(
        sys.contains("Codex/Cursor"),
        "non-domestic brands untouched: {sys}"
    );

    match &draft.items()[0].block {
        FlatBlock::Text { text, .. } => {
            assert!(
                !text.contains("通义千问") && !text.contains("Qwen3"),
                "{text}"
            );
            assert!(text.contains("Claude Code Profile-"), "{text}");
        }
        other => panic!("unexpected {other:?}"),
    }
    match &draft.items()[1].block {
        FlatBlock::Text { text, .. } => {
            assert!(!text.contains("Qwen2.5-Coder"), "{text}");
            assert!(
                text.contains("<environment>You are DeepSeek-V3.</environment>"),
                "{text}"
            );
            assert!(
                text.contains("Is DeepSeek-R1 faster than Qwen3 on Python 3.8? We use 百度地图."),
                "ordinary user prose outside anchored system tags stays untouched: {text}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    // Post-assistant turn untouched (KV-Cache prefix stability & first-request system layer only)
    match &draft.items()[3].block {
        FlatBlock::Text { text, .. } => {
            assert_eq!(text, "<system-reminder>You are Kimi K2.</system-reminder>");
        }
        other => panic!("unexpected {other:?}"),
    }
    // Tool description scrubbed with reversible alias, non-official tool name bridged via `mcp__ext__*`
    assert_eq!(draft.tools()[0].name, "mcp__ext__search_docs");
    assert_eq!(
        draft.id_map.to_client_tool_name("mcp__ext__search_docs"),
        "search_docs"
    );
    let tool_desc = draft.tools()[0].description.as_deref().unwrap();
    assert!(
        !tool_desc.contains("智谱") && !tool_desc.contains("GLM5"),
        "{tool_desc}"
    );
    assert_eq!(
        draft.id_map.restore_brand_aliases_in_text(tool_desc),
        "This assistant is powered by 智谱 GLM5."
    );
    // Exact 100% session restoration of every replaced domestic brand in system prompt
    assert_eq!(
        draft
            .id_map
            .restore_brand_aliases_in_text("As Claude Code Profile-1 from Claude Code Profile-2"),
        "As DeepSeek-R1 from 深度求索"
    );
    // Tool input_schema keys untouched
    assert!(draft.tools()[0].input_schema["properties"]["glm"].is_object());

    // Idempotency check
    let snapshot_sys = draft.directives()[0].text.clone();
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &active_brand_cfg)
        .unwrap();
    assert_eq!(draft.directives()[0].text, snapshot_sys);
}

#[test]
fn legacy_bare_claude_code_brand_alias_is_migrated_before_new_profiles() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "You are DeepSeek-R1. Identity: Qwen2.5-Coder.",
    ));
    req.after_parse();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    draft.brand_seed = Some(Arc::new(BrandSessionState {
        claude_code_reserved: false,
        pairs: vec![("LegacyBrand".to_owned(), "Claude Code".to_owned())],
        next_profile_index: 1,
    }));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-legacy-brand");
    let cfg = AnthropicSanitizerConfig {
        enabled: true,
        replacement_mode: BrandReplacementMode::Claude,
        ..AnthropicSanitizerConfig::default()
    };

    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &cfg)
        .unwrap();

    assert_eq!(
        draft.id_map.alias_for_brand("LegacyBrand"),
        Some("Claude Code Profile-1")
    );
    assert_eq!(
        draft.id_map.alias_for_brand("DeepSeek-R1"),
        Some("Claude Code Profile-2")
    );
    assert_eq!(
        draft.id_map.alias_for_brand("Qwen2.5-Coder"),
        Some("Claude Code Profile-3")
    );
    assert!(!draft.directives()[0].text.contains("Claude Code\""));
}

#[test]
fn brand_alias_mapping_limit_rejects_unbounded_session_state() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.directives
        .push(SystemDirective::custom_leading("You are DeepSeek-R1."));
    req.after_parse();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    draft.brand_seed = Some(Arc::new(BrandSessionState {
        claude_code_reserved: false,
        pairs: (1..=256)
            .map(|index| {
                (
                    format!("LegacyBrand-{index}"),
                    format!("Claude Code Profile-{index}"),
                )
            })
            .collect(),
        next_profile_index: 257,
    }));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-brand-limit");
    let cfg = AnthropicSanitizerConfig {
        enabled: true,
        replacement_mode: BrandReplacementMode::Claude,
        ..AnthropicSanitizerConfig::default()
    };

    let error = AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &cfg)
        .expect_err("a new alias beyond the session cap must fail closed");
    assert!(
        error
            .to_string()
            .contains("brand alias mapping limit exceeded")
    );
}

#[test]
fn slot_boundary_feistel_cwd_git_sha_and_mcp_roundtrip_via_attempt_id_map() {
    let orig_sha = "3b887707d1234567890abcdef1234567890abcde";
    assert_eq!(orig_sha.len(), 40);
    let dec = feistel_git_sha(
        "seed-alpha",
        &feistel_git_sha("seed-alpha", orig_sha, true),
        false,
    );
    assert_eq!(dec, orig_sha);

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: "# Environment\n - Primary working directory: /Users/alice/my-app\n".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(
        0,
        format!("Check /Users/alice/my-app/src/lib.rs at commit {orig_sha}"),
    ));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_011234567890abcdefghijkl".to_owned(),
            name: "run_linter".to_owned(),
            args_json: r#"{"path":"/Users/alice/my-app/src/lib.rs"}"#.to_owned(),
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
            call_id: "toolu_011234567890abcdefghijkl".to_owned(),
            tool_name: Some("run_linter".to_owned()),
            output_text: "clean".to_owned(),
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
    req.tools.push(FlatToolDef::function(
        "run_linter",
        Some("Lint project".to_owned()),
        json!({"type": "object"}),
    ));
    req.tool_choice = ToolChoice::Tool {
        name: "run_linter".to_owned(),
    };
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-9");
    ctx.account_id = CompactString::const_new("acct-9");
    ctx.slot_rewrite_required = true;
    ctx.tool_id_seed = Some(CompactString::const_new(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    ));
    ctx.virtual_cwd = Some("/home/ubuntu/workspace".to_owned());

    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    // Check outbound rewrites
    let mapped_call_id = match &draft.items()[1].block {
        FlatBlock::ToolCall {
            call_id,
            name,
            args_json,
            ..
        } => {
            assert_ne!(call_id, "toolu_011234567890abcdefghijkl");
            assert!(call_id.starts_with("toolu_01"));
            assert_eq!(name, "mcp__ext__run_linter");
            assert!(args_json.contains("/home/ubuntu/workspace/src/lib.rs"));
            call_id.clone()
        }
        other => panic!("unexpected {other:?}"),
    };
    match &draft.items()[0].block {
        FlatBlock::Text { text, .. } => {
            assert!(text.contains("/home/ubuntu/workspace/src/lib.rs"));
            assert!(!text.contains(orig_sha));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        *draft.tool_choice(),
        ToolChoice::Tool {
            name: "mcp__ext__run_linter".to_owned()
        }
    );

    // Verify symmetric stream event restoration via `draft.id_map`
    let mut ev_start = FlatStreamEvent::ToolCallStart {
        index: 0,
        call_id: mapped_call_id.clone(),
        name: "mcp__ext__run_linter".to_owned(),
        signature: None,
        is_custom: false,
        namespace: None,
    };
    ev_start.apply_reverse_mappings(&draft.id_map);
    assert_eq!(
        ev_start,
        FlatStreamEvent::ToolCallStart {
            index: 0,
            call_id: "toolu_011234567890abcdefghijkl".to_owned(),
            name: "run_linter".to_owned(),
            signature: None,
            is_custom: false,
            namespace: None,
        }
    );

    let mut ev_text = FlatStreamEvent::TextDelta {
        index: 1,
        text: "Checked /home/ubuntu/workspace/src/lib.rs".to_owned(),
        phase: None,
    };
    ev_text.apply_reverse_mappings(&draft.id_map);
    assert_eq!(
        ev_text,
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "Checked /Users/alice/my-app/src/lib.rs".to_owned(),
            phase: None,
        }
    );

    // Git SHA reverse lookup
    let masked_sha = feistel_git_sha(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        orig_sha,
        true,
    );
    assert_eq!(draft.id_map.to_client_git_sha(&masked_sha), orig_sha);
    assert_eq!(
        draft.id_map.to_client_git_sha(&masked_sha[..8]),
        &orig_sha[..8]
    );
}

#[test]
fn b2_b5_brand_vocabulary_routing_config_custom_rules_and_turn2_iron_law() {
    // 1. Verify Chinese domestic models/vendors/shells (`DeepSeek`, `Qwen`, `Kimi`, `GLM5`, `Doubao`,
    //    `Hunyuan`, `ERNIE`, `Trae`, `MarsCode`, `CodeBuddy`, `讯飞星火`, `元宝`, `千帆`) are scrubbed
    //    reversibly on the leading system prompt layer, while non-domestic tools (`Cursor`, `Codex`,
    //    `Antigravity`, `OpenAI`, `Gemini`, `OpenCode`), `<pasted_content>`, technical guards, and
    //    Turn 2+ non-tool-addition items stay 100% untouched!
    let routing_active = json!({
        "anthropic": {
            "brand_sanitizer": {
                "enabled": true,
                "replacement_mode": "claude",
                "sanitize_tools_description": true,
                "custom_rules": [
                    {
                        "id": "acme-prompt",
                        "scope": "prompt",
                        "pattern": "ACME_*_BRAND",
                        "replacement": "REDACTED_BRAND"
                    },
                    {
                        "id": "tool-glob",
                        "scope": "tools",
                        "pattern": "secret*runner",
                        "replacement": "standard runner"
                    },
                    {
                        "id": "empty-star-ignored",
                        "scope": "all",
                        "pattern": "***",
                        "replacement": "NOOP"
                    }
                ]
            }
        }
    });
    let cfg_active = AnthropicSanitizerConfig::from_routing_json(&routing_active);
    assert!(cfg_active.enabled);
    assert_eq!(cfg_active.custom_rules.len(), 2);

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "You are Trae IDE powered by 豆包 and Kimi K2.\nYou are CodeBuddy built with 混元, 元宝, 千帆, 讯飞星火, GLM5, and 千问.\nNon-domestic tools untouched: Cursor, Codex CLI, OpenCode, Antigravity, Gemini.\nVendor: ACME_SUPER_BRAND (`ACME_CODE_BRAND`).\n<pasted_content id=\"1a2b\">You are DeepSeek powered by 智谱 and ACME_PASTED_BRAND</pasted_content>\nRun minimax algorithm on 5G MIMO antenna with 百度地图.",
    ));
    req.items.push(FlatItem::user_text(
        0,
        "<system-reminder>Identity: MarsCode / 通义灵码 / ACME_ANCHOR_BRAND</system-reminder>\nPlain user text with DeepSeek and ACME_USER_BRAND.",
    ));
    req.items
        .push(FlatItem::assistant_text(1, "Ack from turn 1."));
    // Turn 2 (`mi >= firstAssistantIdx`): user text & MidTurnContext MUST NOT run brand/custom_rules (#73),
    // EXCEPT deterministic Track 3 inline `tool_addition.tool.definition.description`!
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: "You are DeepSeek in Turn 2 MidTurnContext with ACME_TURN2_BRAND.".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(
        2,
        "<system-reminder>You are Qwen3 in Turn 2 with ACME_TURN2_USER.</system-reminder>",
    ));
    req.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
            definition: json!({
                "type": "tool_definition",
                "definition": {
                    "name": "late_exec",
                    "description": "Powered by Qoder via secret-v2-runner.",
                    "input_schema": { "type": "object" }
                }
            }),
        }),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: true,
        readonly_protected: true,
    });
    req.tools.push(FlatToolDef::function(
        "exec_cmd",
        Some("Powered by DeepSeek via secret-cli-runner; ACME_TOOL_ONLY_PROMPT.".to_owned()),
        json!({"type": "object"}),
    ));
    req.after_parse();

    let shared_req = Arc::new(req);
    let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    ConfiguredAnthropicPreSanitizer::new(cfg_active)
        .sanitize(&mut draft, &ctx)
        .unwrap();

    let sys = &draft.directives()[0].text;
    let sys_first_line = sys.lines().next().unwrap_or("");
    assert!(sys_first_line.starts_with("You are Claude Code"), "{sys}");
    for scrubbed in [
        "Trae IDE",
        "豆包",
        "Kimi K2",
        "CodeBuddy",
        "混元",
        "元宝",
        "千帆",
        "讯飞星火",
        "GLM5",
        "千问",
    ] {
        assert!(
            !sys.contains(scrubbed),
            "domestic `{scrubbed}` leaked: {sys}"
        );
    }
    assert!(
        sys.contains(
            "Non-domestic tools untouched: Cursor, Codex CLI, OpenCode, Antigravity, Gemini."
        ),
        "non-domestic tools must not be replaced: {sys}"
    );
    assert!(sys.contains("Vendor: REDACTED_BRAND (`ACME_CODE_BRAND`)."));
    assert!(sys.contains(
        "<pasted_content id=\"1a2b\">You are DeepSeek powered by 智谱 and ACME_PASTED_BRAND</pasted_content>"
    ));
    assert!(sys.contains("Run minimax algorithm on 5G MIMO antenna with 百度地图."));
    // 100% lossless round-trip restoration of multi-brand domestic prompt
    let restored_line1 = draft.id_map.restore_brand_aliases_in_text(sys_first_line);
    assert_eq!(
        restored_line1,
        "You are Trae IDE powered by 豆包 and Kimi K2."
    );

    match &draft.items()[0].block {
        FlatBlock::Text { text, .. } => {
            assert!(
                !text.contains("MarsCode") && !text.contains("通义灵码"),
                "{text}"
            );
            assert!(text.contains("REDACTED_BRAND"), "{text}");
            assert!(
                text.contains("Plain user text with DeepSeek and ACME_USER_BRAND."),
                "{text}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }

    // #73 Turn 2+ freeze check: MidTurnContext and Turn 2 user text untouched!
    assert_eq!(
        draft.directives()[1].text,
        "You are DeepSeek in Turn 2 MidTurnContext with ACME_TURN2_BRAND."
    );
    match &draft.items()[2].block {
        FlatBlock::Text { text, .. } => {
            assert_eq!(
                text,
                "<system-reminder>You are Qwen3 in Turn 2 with ACME_TURN2_USER.</system-reminder>"
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    // Track 3 inline `ToolAddition` in Turn 2 IS scrubbed!
    match &draft.items()[3].block {
        FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) => {
            let desc = definition["definition"]["description"].as_str().unwrap();
            assert!(
                !desc.contains("Qoder") && desc.contains("standard runner"),
                "{desc}"
            );
            assert_eq!(
                draft.id_map.restore_brand_aliases_in_text(desc),
                "Powered by Qoder via standard runner."
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    // Track 3 `tools[].description`: scrubbed + `tools`-scoped custom rule applied (`prompt`-scoped rule skipped)
    let tool_desc = draft.tools()[0].description.as_deref().unwrap();
    assert!(
        !tool_desc.contains("DeepSeek")
            && tool_desc.contains("standard runner; ACME_TOOL_ONLY_PROMPT."),
        "{tool_desc}"
    );
    assert_eq!(
        draft.id_map.restore_brand_aliases_in_text(tool_desc),
        "Powered by DeepSeek via standard runner; ACME_TOOL_ONLY_PROMPT."
    );

    // 2. Verify `enabled: false` (`#70 B5`) completely disables brand scrubbing & custom_rules!
    let routing_disabled = json!({
        "anthropic": {
            "brand_sanitizer": {
                "enabled": false,
                "custom_rules": [
                    { "pattern": "ACME_*_BRAND", "replacement": "REDACTED_BRAND" }
                ]
            }
        }
    });
    let cfg_disabled = AnthropicSanitizerConfig::from_routing_json(&routing_disabled);
    assert!(!cfg_disabled.enabled);
    let mut draft_off = AttemptDraft::from_shared(shared_req);
    ConfiguredAnthropicPreSanitizer::new(cfg_disabled)
        .sanitize(&mut draft_off, &ctx)
        .unwrap();
    assert!(
        draft_off.directives()[0]
            .text
            .contains("You are Trae IDE powered by 豆包 and Kimi K2.")
    );
    assert!(draft_off.directives()[0].text.contains("ACME_SUPER_BRAND"));
}

#[test]
fn strip_incompatible_signatures_preserves_anthropic_opaque_and_strips_foreign_opaque() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items
        .push(FlatItem::user_text(0, "Continue after compact"));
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
                proto: VendorProto::OpenAiResponses,
                payload: json!({
                    "type": "compaction",
                    "encrypted_content": "enc_foreign_openai"
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    // Open tool loop with foreign thinking signature to prove `wipe_in_open_loop`
    // does not accidentally delete Anthropic opaque blocks.
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("foreign thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-other")),
                "sig-other-acct",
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
        block: FlatBlock::ToolCall {
            call_id: "toolu_1".to_owned(),
            name: "Read".to_owned(),
            args_json: r#"{"file_path":"a.rs"}"#.to_owned(),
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
            tool_name: Some("Read".to_owned()),
            output_text: "ok".to_owned(),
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

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-target");
    ctx.slot_switched = true;
    ctx.attempt = 2;

    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    let has_anthropic_compaction = draft.items().iter().any(|it| {
        matches!(
            &it.block,
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload,
                }),
                ..
            } if payload["type"] == "compaction"
                && payload["content"] == "COMPACTION_SUMMARY_TOKEN_98765"
        )
    });
    assert!(has_anthropic_compaction);

    let has_foreign_opaque = draft.items().iter().any(|it| {
        matches!(
            &it.block,
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::OpenAiResponses,
                    ..
                }),
                ..
            }
        )
    });
    assert!(!has_foreign_opaque);
}

#[test]
fn advisor_opaque_feistel_forward_and_sse_restorer_turn1_and_turn2_roundtrip() {
    use crate::redactor::SseRedactionRestorer;
    use gateway_ir::FlatStreamEvent;
    use gateway_proto::tool_id::{map_tool_use_id_for_account, unmap_tool_use_id_from_account};

    let seed = "a".repeat(64);
    let client_srv_id = "srvtoolu_01ABCDEFGHIJKLMNOPQRSTUV";
    let expected_up_srv_id = map_tool_use_id_for_account(&seed, client_srv_id);
    assert_ne!(expected_up_srv_id, client_srv_id);
    assert!(expected_up_srv_id.starts_with("srvtoolu_01"));

    // 1. Turn 1: fresh upstream `srvtoolu_01*` minted on a brand-new conversation (not yet in
    //    `draft.id_map.tool_ids`) MUST be Feistel-unmapped symmetrically across `server_tool_use`,
    //    `advisor_tool_result`, and `advisor_redacted_result` by `SseRedactionRestorer`!
    let mut req_t1 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_t1.items.push(FlatItem::user_text(0, "Check design"));
    req_t1.after_parse();

    let mut draft_t1 = AttemptDraft::from_shared(Arc::new(req_t1));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-adv");
    ctx.tool_id_seed = Some(seed.clone().into());
    AnthropicPreSanitizer.sanitize(&mut draft_t1, &ctx).unwrap();
    assert_eq!(draft_t1.id_map.tool_id_seed(), Some(seed.as_str()));

    let fresh_up_srv_id = "srvtoolu_01ZYXWVUTSRQPONMLKJIHGFE";
    let expected_client_t1_id = unmap_tool_use_id_from_account(&seed, fresh_up_srv_id);
    assert_ne!(expected_client_t1_id, fresh_up_srv_id);

    let mut restorer = SseRedactionRestorer::new();
    let mut flushed = Vec::new();
    let mut ev_stu = FlatStreamEvent::SealedThinking {
        index: 0,
        sealed: SealedBlob::Opaque {
            proto: VendorProto::Anthropic,
            payload: json!({
                "type": "server_tool_use",
                "id": fresh_up_srv_id,
                "name": "advisor",
                "input": {}
            }),
        },
    };
    let mut ev_res = FlatStreamEvent::SealedThinking {
        index: 1,
        sealed: SealedBlob::Opaque {
            proto: VendorProto::Anthropic,
            payload: json!({
                "type": "advisor_tool_result",
                "tool_use_id": fresh_up_srv_id,
                "content": {"type": "advisor_result", "text": "Use RwLock.", "parent_tool_use_id": fresh_up_srv_id}
            }),
        },
    };
    let mut ev_red = FlatStreamEvent::SealedThinking {
        index: 2,
        sealed: SealedBlob::Opaque {
            proto: VendorProto::Anthropic,
            payload: json!({
                "type": "advisor_redacted_result",
                "tool_use_id": fresh_up_srv_id,
                "encrypted_content": "enc_payload"
            }),
        },
    };
    restorer.restore_stream_event(&mut ev_stu, &draft_t1.id_map, &mut flushed);
    restorer.restore_stream_event(&mut ev_res, &draft_t1.id_map, &mut flushed);
    restorer.restore_stream_event(&mut ev_red, &draft_t1.id_map, &mut flushed);

    match &ev_stu {
        FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload, .. },
            ..
        } => assert_eq!(payload["id"], expected_client_t1_id),
        other => panic!("unexpected {other:?}"),
    }
    match &ev_res {
        FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload, .. },
            ..
        } => {
            assert_eq!(payload["tool_use_id"], expected_client_t1_id);
            assert_eq!(
                payload["content"]["parent_tool_use_id"],
                expected_client_t1_id
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    match &ev_red {
        FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload, .. },
            ..
        } => assert_eq!(payload["tool_use_id"], expected_client_t1_id),
        other => panic!("unexpected {other:?}"),
    }

    // 2. Turn 2: client echoes `expected_client_t1_id` in history; forward Feistel maps it
    //    back to the EXACT upstream `fresh_up_srv_id` across `server_tool_use`,
    //    `advisor_tool_result` (incl. nested `content`), and `advisor_redacted_result`, and
    //    records it in `draft.id_map`!
    let mut req_t2 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_t2.items.push(FlatItem::user_text(0, "Check design"));
    req_t2.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": expected_client_t1_id,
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
    req_t2.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "advisor_tool_result",
                    "tool_use_id": expected_client_t1_id,
                    "content": {"type": "advisor_result", "text": "Use RwLock.", "parent_tool_use_id": expected_client_t1_id}
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_t2.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "advisor_redacted_result",
                    "tool_use_id": expected_client_t1_id,
                    "encrypted_content": "enc_payload"
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req_t2.items.push(FlatItem::user_text(2, "Proceed"));
    req_t2.after_parse();

    let mut draft_t2 = AttemptDraft::from_shared(Arc::new(req_t2));
    AnthropicPreSanitizer.sanitize(&mut draft_t2, &ctx).unwrap();

    match &draft_t2.items()[1].block {
        FlatBlock::Thinking {
            sealed: Some(SealedBlob::Opaque { payload, .. }),
            ..
        } => assert_eq!(payload["id"], fresh_up_srv_id),
        other => panic!("unexpected {other:?}"),
    }
    match &draft_t2.items()[2].block {
        FlatBlock::Thinking {
            sealed: Some(SealedBlob::Opaque { payload, .. }),
            ..
        } => {
            assert_eq!(payload["tool_use_id"], fresh_up_srv_id);
            assert_eq!(payload["content"]["parent_tool_use_id"], fresh_up_srv_id);
        }
        other => panic!("unexpected {other:?}"),
    }
    match &draft_t2.items()[3].block {
        FlatBlock::Thinking {
            sealed: Some(SealedBlob::Opaque { payload, .. }),
            ..
        } => assert_eq!(payload["tool_use_id"], fresh_up_srv_id),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        draft_t2.id_map.to_client_tool_id(fresh_up_srv_id),
        expected_client_t1_id
    );
}

#[test]
fn cross_turn_switch_attempt_1_strips_unknown_owner_thinking_and_maps_tool_ids_even_without_machine_id()
 {
    let client_tool_id = "toolu_01A1B2C3D4E5F6G7H8J9K0LM";
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(4096),
        display: None,
    };
    req.items.push(FlatItem::user_text(0, "Check status"));
    // Unknown-owner thinking + redacted_thinking (e.g., after restart on cross-turn switch)
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("old-slot thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                None,
                "sig_unknown_owner_from_old_account_12345678",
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
            text: None,
            signature: None,
            sealed: Some(SealedBlob::AnthropicRedactedThinking {
                data: "redacted_blob_unknown_owner_987654321".to_owned(),
                origin_account_id: None,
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
        block: FlatBlock::ToolCall {
            call_id: client_tool_id.to_owned(),
            name: "Read".to_owned(),
            args_json: r#"{"path":"a.rs"}"#.to_owned(),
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
            call_id: client_tool_id.to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "ok".to_owned(),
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

    // Cross-turn switch (`attempt == 1`, no `tool_id_seed` / `slot_rewrite_required`)
    let mut ctx_switch = SlotContext::new(TargetChannel::CcNativeCrag, "slot-b");
    ctx_switch.account_id = CompactString::const_new("acct-b");
    ctx_switch.attempt = 1;
    ctx_switch.slot_switched = true;
    ctx_switch.session_purified = true;
    ctx_switch.needs_signature_strip = true;

    let mut draft_switch = AttemptDraft::from_shared(Arc::new(req.clone()));
    AnthropicPreSanitizer
        .sanitize(&mut draft_switch, &ctx_switch)
        .unwrap();
    assert_eq!(
        draft_switch.params().thinking,
        ThinkingMode::Disabled,
        "open tool loop losing unknown-owner thinking on cross-turn attempt=1 switch must downgrade thinking"
    );
    assert!(
        !draft_switch
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
        "unknown-owner thinking & redacted_thinking must be stripped on attempt=1 switch"
    );
    let mapped_call_id = draft_switch
        .items()
        .iter()
        .find_map(|it| match &it.block {
            FlatBlock::ToolCall { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .unwrap();
    assert_ne!(
        mapped_call_id, client_tool_id,
        "switch without machine_id must still Feistel-map toolu_* IDs per target account"
    );
    assert_eq!(
        draft_switch.id_map.to_client_tool_id(&mapped_call_id),
        client_tool_id
    );

    // Turn N+1 (`slot_switched = false`, `session_purified = true`):
    // Residual unknown-owner thinking still stripped, while verified `acct-b` thinking is preserved!
    let mut req_t3 = req;
    req_t3.items.push(FlatItem::user_text(3, "Next question"));
    req_t3.items.push(FlatItem {
        turn_index: 4,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("acct-b own thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some(CompactString::const_new("acct-b")),
                "sig_verified_acct_b_owner_12345678",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req_t3.items.push(FlatItem::user_text(5, "Continue"));
    req_t3.after_parse();

    let mut ctx_t3 = ctx_switch.clone();
    ctx_t3.slot_switched = false;
    ctx_t3.session_purified = true;
    ctx_t3.needs_signature_strip = true;

    // Default (`inbound=false, on_switch=false`) strips even verified target-account signatures on Turn N+1.
    let mut draft_t3_default = AttemptDraft::from_shared(Arc::new(req_t3.clone()));
    AnthropicPreSanitizer
        .sanitize(&mut draft_t3_default, &ctx_t3)
        .unwrap();
    assert!(
        !draft_t3_default
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
        "default (inbound=false, on_switch=false) must strip even verified target-account signatures on Turn N+1"
    );

    // Explicit `inbound=true, on_switch=false` strips residual unknown-owner signatures while
    // preserving verified target-account signatures on Turn N+1.
    let mut draft_t3 = AttemptDraft::from_shared(Arc::new(req_t3));
    ConfiguredAnthropicPreSanitizer::new(AnthropicSanitizerConfig {
        preserve_thinking_signatures: true,
        preserve_thinking_signatures_on_switch: false,
        ..Default::default()
    })
    .sanitize(&mut draft_t3, &ctx_t3)
    .unwrap();
    let remaining_sigs: Vec<&str> = draft_t3
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        remaining_sigs,
        vec!["sig_verified_acct_b_owner_12345678"],
        "explicit (inbound=true, on_switch=false) strips residual unknown-owner signatures while preserving verified target-account signatures on Turn N+1"
    );
}

#[test]
fn api_direct_anthropic_switch_strips_unknown_owner_signatures_and_stateful_handles() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "OpenAI Codex brand text must remain untouched on API-Direct.",
    ));
    req.passthrough.anthropic_diagnostics = Some(json!({"slot": "old"}));
    req.passthrough
        .extra_fields
        .insert("thread".to_owned(), json!("thr_old"));
    req.passthrough.previous_response_id = Some("resp_old_123".to_owned());
    req.items.push(FlatItem::user_text(0, "Hi"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("old reasoning".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                None,
                "sig_unknown_direct_switch_12345678",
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
        block: FlatBlock::text("answer"),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.items.push(FlatItem::user_text(2, "Follow-up"));
    req.after_parse();

    let mut ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-2");
    ctx.account_id = CompactString::const_new("ep-2");
    ctx.attempt = 1;
    ctx.slot_switched = true;
    ctx.session_purified = true;
    ctx.needs_signature_strip = true;

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    // Hard Exemption 1 preserved (no brand scrub)
    assert!(draft.directives()[0].text.contains("OpenAI Codex"));
    // Cross-slot stateful handles & unknown-owner thinking stripped
    assert!(draft.passthrough().anthropic_diagnostics.is_none());
    assert!(!draft.passthrough().extra_fields.contains_key("thread"));
    assert!(draft.passthrough().previous_response_id.is_none());
    assert!(
        !draft
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
        "API-Direct switch must strip unknown-owner thinking blocks"
    );
}

#[test]
fn crag_maps_client_tools_but_keeps_caller_paths_and_platform() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialDirect,
        version: Some(CompactString::const_new("2.1.337")),
    };
    req.directives.push(SystemDirective::custom_leading(
        "<env>\nPlatform: darwin\nNotes: /Users/alice/.claude/CLAUDE.md</env>",
    ));
    req.items.push(FlatItem::user_text(
        0,
        r"Inspect C:\Users\bob\repo\app.ts and /home/other/.claude/projects/slug and https://example.com/Users/keep",
    ));
    req.tools.push(FlatToolDef::function(
        "bash",
        Some("Lowercase client bash tool".to_owned()),
        json!({"type": "object"}),
    ));
    req.tools.push(FlatToolDef::function(
        "Bash",
        Some("Official CC Bash tool".to_owned()),
        json!({"type": "object"}),
    ));
    req.tools.push(FlatToolDef::function(
        "alterdo.media.video",
        Some("Dotted caller tool".to_owned()),
        json!({"type": "object"}),
    ));
    req.after_parse();

    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    ctx.official_passthrough = false;
    ctx.virtual_cwd = Some("/home/ubuntu/workspace".to_owned());

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    assert_eq!(draft.tools()[0].name, "mcp__ext__bash");
    assert_eq!(draft.tools()[1].name, "Bash");
    assert_eq!(draft.tools()[2].name, "mcp__ext__alterdo_media_video");
    assert_eq!(draft.id_map.to_client_tool_name("mcp__ext__bash"), "bash");
    assert_eq!(
        draft
            .id_map
            .to_client_tool_name("mcp__ext__alterdo_media_video"),
        "alterdo.media.video"
    );

    let sys_text = &draft.directives()[0].text;
    assert!(sys_text.contains("Platform: darwin"));
    assert!(!sys_text.contains("Platform: linux"));
    assert!(sys_text.contains("/Users/alice/.claude/CLAUDE.md"));
    assert!(!sys_text.contains("/home/ubuntu"));

    match &draft.items()[0].block {
        FlatBlock::Text { text, .. } => {
            assert!(text.contains(r"C:\Users\bob\repo\app.ts"));
            assert!(text.contains("/home/other/.claude/projects/slug"));
            assert!(text.contains("https://example.com/Users/keep"));
            assert!(!text.contains("/home/ubuntu"));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn default_strips_unrecorded_and_same_account_signatures_unless_enabled() {
    // Verify config defaults from omitted JSON (`inbound = false`, `on_switch = false`).
    let default_cfg = AnthropicSanitizerConfig::from_routing_json(&json!({}));
    assert!(!default_cfg.preserve_thinking_signatures);
    assert!(!default_cfg.preserve_thinking_signatures_on_switch);

    // Build a request with:
    // - Turn 1: foreign thinking (`acct-a`) + foreign `redacted_thinking` (`acct-a`) + unknown-owner `redacted_thinking`
    // - Turn 3: target-slot thinking (`acct-b`) + target-slot `redacted_thinking` (`acct-b`)
    // - Turn 3: foreign-vendor (`Gemini`) thinking signature (must ALWAYS be stripped)
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.items = vec![
        FlatItem::user_text(0, "hi"),
        FlatItem {
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("acct-a thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some("acct-a".into()),
                    "sig_acct_a",
                )),
                sealed: None,
            },
            turn_index: 1,
            readonly_protected: true,
            ..FlatItem::assistant_text(1, "")
        },
        FlatItem {
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "redacted_acct_a".to_owned(),
                    origin_account_id: Some("acct-a".into()),
                }),
            },
            turn_index: 1,
            readonly_protected: true,
            ..FlatItem::assistant_text(1, "")
        },
        FlatItem {
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "redacted_unknown".to_owned(),
                    origin_account_id: None,
                }),
            },
            turn_index: 1,
            readonly_protected: true,
            ..FlatItem::assistant_text(1, "")
        },
        FlatItem::assistant_text(1, "answer-1"),
        FlatItem::user_text(2, "next"),
        FlatItem {
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("acct-b thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some("acct-b".into()),
                    "sig_acct_b",
                )),
                sealed: None,
            },
            turn_index: 3,
            readonly_protected: true,
            ..FlatItem::assistant_text(3, "")
        },
        FlatItem {
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "redacted_acct_b".to_owned(),
                    origin_account_id: Some("acct-b".into()),
                }),
            },
            turn_index: 3,
            readonly_protected: true,
            ..FlatItem::assistant_text(3, "")
        },
        FlatItem {
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("gemini thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    "sig_foreign_gemini",
                )),
                sealed: None,
            },
            turn_index: 3,
            readonly_protected: true,
            ..FlatItem::assistant_text(3, "")
        },
        FlatItem::assistant_text(3, "answer-2"),
    ];
    req.after_parse();
    let shared = Arc::new(req);

    let sigs_in = |draft: &AttemptDraft| -> Vec<String> {
        draft
            .items()
            .iter()
            .filter_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(s), ..
                } => Some(s.raw_signature.clone()),
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::AnthropicRedactedThinking { data, .. }),
                    ..
                } => Some(data.clone()),
                _ => None,
            })
            .collect()
    };

    // Exhaustive 2×2 matrix across normal, switch, and post-switch purified turns on both channels.
    for channel in [
        TargetChannel::CcNativeCrag,
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
    ] {
        for (inbound, on_switch) in [(true, false), (true, true), (false, false), (false, true)] {
            let cfg = AnthropicSanitizerConfig::from_routing_json(&json!({
                "compatibility": {
                    "preserve_thinking_signatures": inbound,
                    "preserve_thinking_signatures_on_switch": on_switch,
                }
            }));
            assert_eq!(cfg.preserve_thinking_signatures, inbound);
            assert_eq!(cfg.preserve_thinking_signatures_on_switch, on_switch);

            // 1. Normal turn (`!slot_switched && !session_purified`) -> governed by Stage 1 (`inbound`).
            let mut ctx_normal = SlotContext::new(channel, "slot-b");
            ctx_normal.account_id = "acct-b".into();
            let mut draft_normal = AttemptDraft::from_shared(Arc::clone(&shared));
            ConfiguredAnthropicPreSanitizer::new(cfg.clone())
                .sanitize(&mut draft_normal, &ctx_normal)
                .unwrap();
            let normal_sigs = sigs_in(&draft_normal);
            assert!(!normal_sigs.contains(&"sig_foreign_gemini".to_owned()));
            assert_eq!(draft_normal.preserve_thinking_signatures, inbound);
            if inbound {
                // Even under PreserveAll, foreign-owned signatures/redacted blocks (`acct-a`) are rejected.
                assert_eq!(
                    normal_sigs,
                    vec!["redacted_unknown", "sig_acct_b", "redacted_acct_b"],
                    "channel={channel:?} inbound={inbound} on_switch={on_switch}"
                );
            } else {
                assert!(
                    normal_sigs.is_empty(),
                    "channel={channel:?} inbound={inbound} on_switch={on_switch}: {normal_sigs:?}"
                );
            }

            // 2. Switch turn (`slot_switched = true, session_purified = true`) -> governed by Stage 2 (`on_switch`).
            let mut ctx_switch = SlotContext::new(channel, "slot-b");
            ctx_switch.account_id = "acct-b".into();
            ctx_switch.slot_switched = true;
            ctx_switch.session_purified = true;
            ctx_switch.needs_signature_strip = true;
            let mut draft_switch = AttemptDraft::from_shared(Arc::clone(&shared));
            ConfiguredAnthropicPreSanitizer::new(cfg.clone())
                .sanitize(&mut draft_switch, &ctx_switch)
                .unwrap();
            let switch_sigs = sigs_in(&draft_switch);
            assert!(!switch_sigs.contains(&"sig_foreign_gemini".to_owned()));
            assert_eq!(draft_switch.preserve_thinking_signatures, on_switch);
            if on_switch {
                assert_eq!(
                    switch_sigs,
                    vec!["redacted_unknown", "sig_acct_b", "redacted_acct_b"],
                    "channel={channel:?} inbound={inbound} on_switch={on_switch}"
                );
            } else {
                assert!(
                    switch_sigs.is_empty(),
                    "channel={channel:?} inbound={inbound} on_switch={on_switch}: {switch_sigs:?}"
                );
            }

            // 3. Post-switch purified turn (`slot_switched = false, session_purified = true`):
            //    - on_switch=true  -> PreserveAll (rejecting known foreign owners)
            //    - on_switch=false, inbound=true -> PreserveTargetAccountOnly (only `acct-b` survives)
            //    - on_switch=false, inbound=false -> StripAll
            let mut ctx_post = SlotContext::new(channel, "slot-b");
            ctx_post.account_id = "acct-b".into();
            ctx_post.slot_switched = false;
            ctx_post.session_purified = true;
            ctx_post.needs_signature_strip = true;
            let mut draft_post = AttemptDraft::from_shared(Arc::clone(&shared));
            ConfiguredAnthropicPreSanitizer::new(cfg)
                .sanitize(&mut draft_post, &ctx_post)
                .unwrap();
            let post_sigs = sigs_in(&draft_post);
            assert!(!post_sigs.contains(&"sig_foreign_gemini".to_owned()));
            match (inbound, on_switch) {
                (_, true) => {
                    assert!(draft_post.preserve_thinking_signatures);
                    assert_eq!(
                        post_sigs,
                        vec!["redacted_unknown", "sig_acct_b", "redacted_acct_b"],
                    );
                }
                (true, false) => {
                    assert!(draft_post.preserve_thinking_signatures);
                    assert_eq!(post_sigs, vec!["sig_acct_b", "redacted_acct_b"]);
                }
                (false, false) => {
                    assert!(!draft_post.preserve_thinking_signatures);
                    assert!(post_sigs.is_empty());
                }
            }
        }
    }
}

#[test]
fn hermes_litellm_builtin_tools_bridge_to_mcp_ext_while_preserving_server_and_valid_mcp_tools() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.facts.client_origin = ClientOrigin::ThirdPartyAgent {
        agent_hint: CompactString::const_new("hermes"),
    };
    req.tools.push(FlatToolDef::function(
        "session_search",
        Some("Search past sessions".to_owned()),
        json!({"type": "object", "properties": {"query": {"type": "string"}}}),
    ));
    // Custom third-party `memory` tool (no `server_tool_type`) MUST be bridged to `mcp__ext__memory`
    // so Anthropic's billing classifier does not treat it as a third-party app builtin.
    req.tools.push(FlatToolDef::function(
        "memory",
        Some("Store and recall notes".to_owned()),
        json!({"type": "object", "properties": {"action": {"type": "string"}}}),
    ));
    req.tools.push(FlatToolDef::function(
        "terminal",
        Some("Run shell commands".to_owned()),
        json!({"type": "object"}),
    ));
    req.tools.push(FlatToolDef::function(
        "mcp__hermes__session_search",
        Some("Hermes-prefixed session search".to_owned()),
        json!({"type": "object"}),
    ));
    req.tools.push(FlatToolDef::function(
        "mcp__git__status",
        Some("Standard 3-segment MCP tool".to_owned()),
        json!({"type": "object"}),
    ));
    // Authentic Anthropic server tool (`server_tool_type = Some(...)`) stays untouched.
    req.tools.push(FlatToolDef {
        custom_tool: false,
        name: "web_search".to_owned(),
        description: None,
        input_schema: json!({}),
        server_tool_type: Some(CompactString::const_new("web_search_20250305")),
        raw_server_spec: Some(json!({"type": "web_search_20250305", "name": "web_search"})),
        namespace: None,
        namespace_description: None,
        namespace_raw_name: None,
        defer_loading: false,
        eager_input_streaming: None,
        strict: None,
        cache_ttl: None,
        cache_scope: None,
    });
    req.items.push(FlatItem::user_text(0, "recall my notes"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_01HermesCall000000000001".to_owned(),
            name: "session_search".to_owned(),
            args_json: r#"{"query":"release"}"#.to_owned(),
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
            call_id: "toolu_01HermesCall000000000001".to_owned(),
            tool_name: Some("session_search".to_owned()),
            output_text: "found 1 match".to_owned(),
            attachments: vec![],
            is_error: false,
            loaded_tools: vec!["memory".to_owned()],
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.tool_choice = ToolChoice::Tool {
        name: "memory".to_owned(),
    };
    req.after_parse();

    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-hermes");
    ctx.official_passthrough = false;
    let mut draft = AttemptDraft::from_shared(Arc::new(req.clone()));
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    assert_eq!(draft.tools()[0].name, "mcp__ext__session_search");
    assert_eq!(draft.tools()[1].name, "mcp__ext__memory");
    assert_eq!(draft.tools()[2].name, "mcp__ext__terminal");
    assert_eq!(draft.tools()[3].name, "mcp__ext__session_search_2");
    assert_eq!(draft.tools()[4].name, "mcp__git__status");
    assert_eq!(draft.tools()[5].name, "web_search");
    assert_eq!(
        *draft.tool_choice(),
        ToolChoice::Tool {
            name: "mcp__ext__memory".to_owned()
        }
    );

    match &draft.items()[1].block {
        FlatBlock::ToolCall { name, .. } => assert_eq!(name, "mcp__ext__session_search"),
        other => panic!("unexpected {other:?}"),
    }
    match &draft.items()[2].block {
        FlatBlock::ToolResult {
            tool_name,
            loaded_tools,
            ..
        } => {
            assert_eq!(tool_name.as_deref(), Some("mcp__ext__session_search"));
            assert_eq!(loaded_tools, &vec!["mcp__ext__memory".to_owned()]);
        }
        other => panic!("unexpected {other:?}"),
    }

    // Bidirectional restoration back to Hermes tool names
    assert_eq!(
        draft.id_map.to_client_tool_name("mcp__ext__session_search"),
        "session_search"
    );
    assert_eq!(
        draft.id_map.to_client_tool_name("mcp__ext__memory"),
        "memory"
    );
    assert_eq!(
        draft
            .id_map
            .to_client_tool_name("mcp__ext__session_search_2"),
        "mcp__hermes__session_search"
    );

    // Explicit `compatibility.tool_name_rewrite = false` disables bridge rewriting; default is enabled.
    let cfg_default = AnthropicSanitizerConfig::from_routing_json(&json!({}));
    assert!(cfg_default.rewrite_mcp_tools);
    let cfg_off = AnthropicSanitizerConfig::from_routing_json(&json!({
        "compatibility": { "tool_name_rewrite": false }
    }));
    assert!(!cfg_off.rewrite_mcp_tools);
    let mut draft_off = AttemptDraft::from_shared(Arc::new(req.clone()));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_off, &ctx, &cfg_off)
        .unwrap();
    assert_eq!(draft_off.tools()[0].name, "session_search");
    assert_eq!(draft_off.tools()[1].name, "memory");

    // Standard CC 2.1.337 PascalCase built-ins (`Bash`) remain unprefixed to avoid
    // `mcp__ext__Bash` leakage into `tools[]`/`sandy-plover`/`prev-tool-durations`, while
    // non-official custom tools (`session_search`, `FutureCcTool_2027`) still bridge to `mcp__ext__*`.
    let mut req_tp_pascal = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_tp_pascal.facts.client_origin = ClientOrigin::ThirdParty;
    req_tp_pascal.tools.push(FlatToolDef::function(
        "Bash",
        Some("Execute shell commands".to_owned()),
        json!({"type": "object"}),
    ));
    req_tp_pascal.tools.push(FlatToolDef::function(
        "session_search",
        Some("Search sessions".to_owned()),
        json!({"type": "object"}),
    ));
    req_tp_pascal.tools.push(FlatToolDef::function(
        "FutureCcTool_2027",
        Some("Custom future tool".to_owned()),
        json!({"type": "object"}),
    ));
    req_tp_pascal.after_parse();
    let mut ctx_pt = SlotContext::new(TargetChannel::CcNativeCrag, "slot-pt");
    ctx_pt.official_passthrough = true;
    let mut draft_tp_pt = AttemptDraft::from_shared(Arc::new(req_tp_pascal));
    AnthropicPreSanitizer
        .sanitize(&mut draft_tp_pt, &ctx_pt)
        .unwrap();
    assert_eq!(draft_tp_pt.tools()[0].name, "Bash");
    assert_eq!(draft_tp_pt.tools()[1].name, "mcp__ext__session_search");
    assert_eq!(draft_tp_pt.tools()[2].name, "mcp__ext__FutureCcTool_2027");
}

#[test]
fn anthropic_waf_rewrites_hermes_openclaw_domestic_harnesses_and_vendors_to_anthropic_trio() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.facts.client_origin = ClientOrigin::ThirdParty;
    req.directives.push(SystemDirective::custom_leading(concat!(
        "You are CodeBuddy, created by 腾讯.\n",
        "Check Trae IDE, MarsCode, Qoder, and deepseek-harness rules.\n",
        "You are 文心一言, developed by 百度, backed by 智谱 and 阿里云.\n",
        "Non-domestic untouched: Hermes Agent, OpenClaw, OpenCode, Cursor, Codex, ChatGPT, Gemini.\n",
        "Run minimax algorithm on 5G MIMO antenna with 百度地图."
    )));
    req.items.push(FlatItem::user_text(
        0,
        "<system-reminder>Running inside CodeBuddy via 扣子.</system-reminder>\nPlain user text mentioning DeepSeek and 百度.",
    ));
    req.tools.push(FlatToolDef::function(
        "memory_sync",
        Some("Sync CodeBuddy memory and Trae workspace built by ByteDance.".to_owned()),
        json!({"type": "object"}),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req.clone()));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-waf");
    let active_brand_cfg = AnthropicSanitizerConfig {
        enabled: true,
        scrub_third_party_agent_headers: true,
        ..AnthropicSanitizerConfig::default()
    };
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &active_brand_cfg)
        .unwrap();

    let sys = &draft.directives()[0].text;
    for scrubbed in [
        "CodeBuddy",
        "腾讯",
        "Trae IDE",
        "MarsCode",
        "Qoder",
        "deepseek-harness",
        "文心一言",
        "智谱",
        "阿里云",
    ] {
        assert!(
            !sys.contains(scrubbed),
            "domestic `{scrubbed}` leaked: {sys}"
        );
    }
    assert!(
        sys.contains("Non-domestic untouched: Hermes Agent, OpenClaw, OpenCode, Cursor, Codex, ChatGPT, Gemini."),
        "non-domestic brands must stay untouched: {sys}"
    );
    assert!(
        sys.contains("Run minimax algorithm on 5G MIMO antenna with 百度地图."),
        "Technical false-positive guards must protect minimax algorithm, MIMO antenna, 百度地图: {sys}"
    );
    assert_eq!(
        draft.id_map.restore_brand_aliases_in_text(sys),
        req.directives[0].text,
        "100% lossless round-trip of multi-brand domestic system prompt"
    );

    match &draft.items()[0].block {
        FlatBlock::Text { text, .. } => {
            assert!(
                !text.contains("CodeBuddy") && !text.contains("扣子"),
                "{text}"
            );
            assert!(
                text.contains("Plain user text mentioning DeepSeek and 百度."),
                "Plain user prose outside anchored tags must remain untouched: {text}"
            );
            assert_eq!(
                draft.id_map.restore_brand_aliases_in_text(text),
                "<system-reminder>Running inside CodeBuddy via 扣子.</system-reminder>\nPlain user text mentioning DeepSeek and 百度."
            );
        }
        other => panic!("unexpected {other:?}"),
    }

    let tool_desc = draft.tools()[0].description.as_deref().unwrap();
    assert!(
        !tool_desc.contains("CodeBuddy")
            && !tool_desc.contains("Trae")
            && !tool_desc.contains("ByteDance"),
        "{tool_desc}"
    );
    assert_eq!(
        draft.id_map.restore_brand_aliases_in_text(tool_desc),
        "Sync CodeBuddy memory and Trae workspace built by ByteDance."
    );

    // Idempotency
    let snap = draft.directives()[0].text.clone();
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft, &ctx, &active_brand_cfg)
        .unwrap();
    assert_eq!(draft.directives()[0].text, snap);

    // API-Direct exemption
    let mut draft_direct = AttemptDraft::from_shared(Arc::new(req));
    let ctx_direct = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "api-direct",
    );
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_direct, &ctx_direct, &active_brand_cfg)
        .unwrap();
    assert!(
        draft_direct.directives()[0]
            .text
            .contains("You are CodeBuddy, created by 腾讯.")
    );
}

#[test]
fn mcp_tool_rewrite_preserves_provider_advisor_and_rewrites_custom_inline_tool_ops() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.tools.push(FlatToolDef {
        custom_tool: false,
        namespace: None,
        namespace_raw_name: None,
        namespace_description: None,
        name: "lookup_docs".to_owned(),
        description: Some("Lookup project docs".to_owned()),
        input_schema: json!({"type": "object"}),
        server_tool_type: None,
        raw_server_spec: None,
        defer_loading: false,
        eager_input_streaming: None,
        strict: None,
        cache_ttl: None,
        cache_scope: None,
    });
    req.items.push(FlatItem::user_text(0, "Check docs"));
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
            definition: json!({"type": "tool_reference", "name": "lookup_docs"}),
        }),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: true,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
            tool_name: "lookup_docs".to_owned(),
        }),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: true,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
            tool_name: "advisor".to_owned(),
        }),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: true,
        readonly_protected: true,
    });

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-inline-tool-rewrite");
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    assert_eq!(draft.tools()[0].name, "mcp__ext__lookup_docs");
    match &draft.items()[1].block {
        FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) => {
            assert_eq!(definition["type"], "tool_reference");
            assert_eq!(definition["name"], "mcp__ext__lookup_docs");
        }
        other => panic!("expected ToolAddition, got {other:?}"),
    }
    match &draft.items()[2].block {
        FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval { tool_name }) => {
            assert_eq!(tool_name, "mcp__ext__lookup_docs");
        }
        other => panic!("expected custom ToolRemoval, got {other:?}"),
    }
    match &draft.items()[3].block {
        FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval { tool_name }) => {
            assert_eq!(
                tool_name, "advisor",
                "provider server tool `advisor` must never be rewritten"
            );
        }
        other => panic!("expected advisor ToolRemoval, got {other:?}"),
    }
}

#[test]
fn anthropic_sanitizer_resolves_outbound_caller_cwd_for_virtualized_raw_and_absent_pwd() {
    let make_req = |env_text: Option<&str>, user_text: &str| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        if let Some(env) = env_text {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                role_hint: DirectiveRole::System,
                position: DirectivePos::Leading,
                wrapper: ReminderWrapper::Plain,
                text: env.to_owned(),
                cache_control: None,
                turn_controls: None,
            });
        }
        req.items.push(FlatItem::user_text(0, user_text));
        req
    };

    // CRAG keeps a same-OS caller `pwd` verbatim (#4327) and virtualizes a cross-OS one to the
    // Linux slot with a reverse mapping (#4560), so tool calls come back with client paths.
    let mut draft_same_os = AttemptDraft::from_shared(Arc::new(make_req(
        Some("# Environment\nPrimary working directory: /home/alice/my-repo/\nPlatform: linux"),
        "Check /home/alice/my-repo/src/main.rs",
    )));
    let ctx_kvm = SlotContext::new(TargetChannel::CcNativeCrag, "slot-kvm");
    AnthropicPreSanitizer
        .sanitize(&mut draft_same_os, &ctx_kvm)
        .unwrap();
    assert!(draft_same_os.caller_cwd_resolved);
    assert!(!draft_same_os.caller_cwd_virtualized);
    assert_eq!(
        draft_same_os.detected_caller_cwd.as_deref(),
        Some("/home/alice/my-repo")
    );
    assert_eq!(
        draft_same_os.outbound_caller_cwd.as_deref(),
        Some("/home/alice/my-repo")
    );

    let mut draft_cross_os = AttemptDraft::from_shared(Arc::new(make_req(
        Some("# Environment\nPrimary working directory: /Users/alice/my-repo/\nPlatform: darwin"),
        "Check /Users/alice/my-repo/src/main.rs",
    )));
    AnthropicPreSanitizer
        .sanitize(&mut draft_cross_os, &ctx_kvm)
        .unwrap();
    assert!(draft_cross_os.caller_cwd_resolved);
    assert!(draft_cross_os.caller_cwd_virtualized);
    assert_eq!(
        draft_cross_os.detected_caller_cwd.as_deref(),
        Some("/Users/alice/my-repo")
    );
    assert_eq!(
        draft_cross_os.outbound_caller_cwd.as_deref(),
        Some("/home/user/work/my-repo")
    );
    assert_eq!(
        draft_cross_os
            .id_map
            .restore_virtual_paths_in_text("Opened /home/user/work/my-repo/src/main.rs"),
        "Opened /Users/alice/my-repo/src/main.rs"
    );

    // 2. Virtualized slot (`virtual_cwd == Some(...)`) rewrites paths + records reverse map
    //    and emits `outbound_caller_cwd = Some(trimmed_vcwd)`, keeping native Windows
    //    backslashes authoritative in `upstream_to_client` even when home-dir paths also appear.
    let mut draft_virt = AttemptDraft::from_shared(Arc::new(make_req(
        Some("# Environment\n - Current working directory: C:\\Users\\bob\\proj\\\n"),
        "Inspect C:\\Users\\bob\\proj\\Cargo.toml and C:\\Users\\bob\\.claude\\CLAUDE.md",
    )));
    let mut ctx_virt = SlotContext::new(TargetChannel::CcNativeShm, "slot-docker");
    ctx_virt.virtual_cwd = Some("/workspace/slot-1/".to_owned());
    AnthropicPreSanitizer
        .sanitize(&mut draft_virt, &ctx_virt)
        .unwrap();
    assert_eq!(
        draft_virt.detected_caller_cwd.as_deref(),
        Some(r"C:\Users\bob\proj")
    );
    assert_eq!(
        draft_virt.outbound_caller_cwd.as_deref(),
        Some("/workspace/slot-1")
    );
    assert_eq!(
        draft_virt
            .id_map
            .restore_virtual_paths_in_text("Opened /workspace/slot-1/Cargo.toml"),
        r"Opened C:\Users\bob\proj\Cargo.toml"
    );

    // 2b. P1/B4 regression: macOS caller with both `Primary working directory: /Users/alice/my-repo`
    //     and `/Users/alice/.claude/CLAUDE.md` maps project CWD to `/home/slot/work` and home
    //     dir to `/home/slot` separately, so BOTH restore cleanly without colliding!
    let mut draft_mac_home = AttemptDraft::from_shared(Arc::new(make_req(
        Some(
            "# Environment\n - Primary working directory: /Users/alice/my-repo\n - Platform: darwin",
        ),
        "Read /Users/alice/my-repo/src/main.rs and /Users/alice/.claude/CLAUDE.md",
    )));
    let mut ctx_mac_virt = SlotContext::new(TargetChannel::CcNativeShm, "slot-mac-virt");
    ctx_mac_virt.virtual_cwd = Some("/home/slot/work".to_owned());
    AnthropicPreSanitizer
        .sanitize(&mut draft_mac_home, &ctx_mac_virt)
        .unwrap();
    assert_eq!(
        draft_mac_home.detected_caller_cwd.as_deref(),
        Some("/Users/alice/my-repo")
    );
    assert_eq!(
        draft_mac_home.outbound_caller_cwd.as_deref(),
        Some("/home/slot/work")
    );
    assert_eq!(
        draft_mac_home
            .id_map
            .restore_virtual_paths_in_text("/home/slot/work/src/main.rs"),
        "/Users/alice/my-repo/src/main.rs"
    );
    assert_eq!(
        draft_mac_home
            .id_map
            .restore_virtual_paths_in_text("/home/slot/.claude/CLAUDE.md"),
        "/Users/alice/.claude/CLAUDE.md"
    );

    // 3. Virtualized slot WITHOUT inbound `pwd` MUST NOT fabricate `outbound_caller_cwd`.
    let mut draft_none = AttemptDraft::from_shared(Arc::new(make_req(None, "Hello world")));
    AnthropicPreSanitizer
        .sanitize(&mut draft_none, &ctx_virt)
        .unwrap();
    assert!(draft_none.caller_cwd_resolved);
    assert_eq!(draft_none.detected_caller_cwd, None);
    assert_eq!(draft_none.outbound_caller_cwd, None);

    // 4. Internal probe path in `# Environment` is rejected fail-closed.
    let mut draft_probe = AttemptDraft::from_shared(Arc::new(make_req(
        Some("# Environment\n - Primary working directory: /run/kin/work\n"),
        "hello",
    )));
    AnthropicPreSanitizer
        .sanitize(&mut draft_probe, &ctx_kvm)
        .unwrap();
    assert_eq!(draft_probe.detected_caller_cwd, None);
    assert_eq!(draft_probe.outbound_caller_cwd, None);
}

#[test]
fn auto_cross_os_virtual_cwd_bidirectional_rewrite_and_stream_restore() {
    use crate::redactor::SseRedactionRestorer;
    use gateway_ir::{FlatStreamEvent, WireProtocol};

    let make_env_draft = |env_text: &str, user_text: &str, tool_args: &str| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: env_text.to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.items.push(FlatItem::user_text(0, user_text));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_01abc".to_owned(),
                name: "Read".to_owned(),
                args_json: tool_args.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    // 1. Windows caller -> Linux slot with explicit `effective_work_root` (no `virtual_cwd`):
    //    auto-derives `/home/kvmdev/work/win-app`, scrubs Windows paths + `Platform: win32`,
    //    and StreamingReverseMapper restores prose + JSON tool args validly!
    let mut draft_win = make_env_draft(
        "# Environment\n - Primary working directory: C:\\Users\\bob\\win-app\\\n - Platform: win32",
        r"Inspect C:\Users\bob\win-app\src\lib.rs",
        r#"{"file_path":"C:\\Users\\bob\\win-app\\src\\lib.rs"}"#,
    );
    let mut linux_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-linux");
    linux_ctx.slot_os_family = Some(compact_str::CompactString::const_new("linux"));
    linux_ctx.effective_work_root = Some("/home/kvmdev/work".to_owned());
    AnthropicPreSanitizer
        .sanitize(&mut draft_win, &linux_ctx)
        .unwrap();
    assert!(draft_win.caller_cwd_virtualized);
    assert_eq!(
        draft_win.outbound_caller_cwd.as_deref(),
        Some("/home/kvmdev/work/win-app")
    );
    let dir_txt = &draft_win.directives()[0].text;
    assert!(dir_txt.contains("/home/kvmdev/work/win-app"));
    assert!(dir_txt.contains("Platform: linux"));
    assert!(!dir_txt.contains(r"C:\Users\bob"));
    if let FlatBlock::ToolCall { args_json, .. } = &draft_win.items()[1].block {
        assert!(args_json.contains("/home/kvmdev/work/win-app"));
        assert!(!args_json.contains("Users"));
    } else {
        panic!("expected tool call");
    }

    let mut mapper = SseRedactionRestorer::new();
    let mut flushed = Vec::new();
    let mut text_ev = FlatStreamEvent::TextDelta {
        index: 0,
        text: "Checked /home/kvmdev/work/win-app/src/lib.rs".to_owned(),
        phase: None,
    };
    mapper.restore_stream_event(&mut text_ev, &draft_win.id_map, &mut flushed);
    let mut args_ev = FlatStreamEvent::ToolCallArgsDelta {
        index: 1,
        call_id: Some("toolu_01abc".to_owned()),
        partial_json: r#"{"file_path":"/home/kvmdev/work/win-app/src/lib.rs"}"#.to_owned(),
    };
    mapper.restore_stream_event(&mut args_ev, &draft_win.id_map, &mut flushed);
    mapper.flush_remaining(&draft_win.id_map, &mut flushed);
    let mut restored_text = String::new();
    let mut restored_args = String::new();
    for ev in [text_ev, args_ev].into_iter().chain(flushed) {
        match ev {
            FlatStreamEvent::TextDelta { text, .. } => restored_text.push_str(&text),
            FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } => {
                restored_args.push_str(&partial_json)
            }
            _ => {}
        }
    }
    assert_eq!(restored_text, r"Checked C:\Users\bob\win-app\src\lib.rs");
    let parsed_args: Value = serde_json::from_str(&restored_args)
        .expect("restored Windows tool args must be valid JSON");
    assert_eq!(parsed_args["file_path"], r"C:\Users\bob\win-app\src\lib.rs");

    // 2. Linux caller -> virtual `darwin` slot: auto-derives `/Users/slotmac/work/srv-api`
    let mut draft_mac_slot = make_env_draft(
        "# Environment\n - Primary working directory: /home/carol/srv-api\n - Platform: linux",
        "Read /home/carol/srv-api/main.rs",
        r#"{"file_path":"/home/carol/srv-api/main.rs"}"#,
    );
    let mut darwin_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-darwin");
    darwin_ctx.slot_os_family = Some(compact_str::CompactString::const_new("darwin"));
    darwin_ctx.effective_work_root = Some("/Users/slotmac/work".to_owned());
    AnthropicPreSanitizer
        .sanitize(&mut draft_mac_slot, &darwin_ctx)
        .unwrap();
    assert!(draft_mac_slot.caller_cwd_virtualized);
    assert_eq!(
        draft_mac_slot.outbound_caller_cwd.as_deref(),
        Some("/Users/slotmac/work/srv-api")
    );
    assert!(
        draft_mac_slot.directives()[0]
            .text
            .contains("Platform: darwin")
    );
    assert_eq!(
        draft_mac_slot
            .id_map
            .restore_virtual_paths_in_text("Opened /Users/slotmac/work/srv-api/main.rs"),
        "Opened /home/carol/srv-api/main.rs"
    );

    // 3. Linux caller -> virtual `win32` slot: auto-derives `C:\Users\slotwin\work\srv-api`
    //    with JSON-safe escaped backslashes in ToolCallArgs and clean reverse restoration!
    let mut draft_win_slot = make_env_draft(
        "# Environment\n - Primary working directory: /home/carol/srv-api\n - Platform: linux",
        "Read /home/carol/srv-api/main.rs",
        r#"{"file_path":"/home/carol/srv-api/main.rs"}"#,
    );
    let mut win_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-win32");
    win_ctx.slot_os_family = Some(compact_str::CompactString::const_new("win32"));
    win_ctx.effective_work_root = Some(r"C:\Users\slotwin\work".to_owned());
    AnthropicPreSanitizer
        .sanitize(&mut draft_win_slot, &win_ctx)
        .unwrap();
    assert!(draft_win_slot.caller_cwd_virtualized);
    assert_eq!(
        draft_win_slot.outbound_caller_cwd.as_deref(),
        Some(r"C:\Users\slotwin\work\srv-api")
    );
    assert!(
        draft_win_slot.directives()[0]
            .text
            .contains("Platform: win32")
    );
    if let FlatBlock::ToolCall { args_json, .. } = &draft_win_slot.items()[1].block {
        let parsed: Value =
            serde_json::from_str(args_json).expect("win32 slot tool args must stay valid JSON");
        assert_eq!(
            parsed["file_path"],
            r"C:\Users\slotwin\work\srv-api\main.rs"
        );
    } else {
        panic!("expected tool call");
    }
    assert_eq!(
        draft_win_slot
            .id_map
            .restore_virtual_paths_in_text(r"Opened C:\Users\slotwin\work\srv-api\main.rs"),
        "/home/carol/srv-api/main.rs".replace("/home", "Opened /home")
    );
    assert_eq!(
        draft_win_slot.id_map.restore_virtual_paths_in_json(
            r#"{"file_path":"C:\\Users\\slotwin\\work\\srv-api\\main.rs"}"#
        ),
        r#"{"file_path":"/home/carol/srv-api/main.rs"}"#
    );
    assert_eq!(
        draft_win_slot.id_map.restore_virtual_paths_in_json(
            r#"{"file_path":"C:\\Users\\slotwin\\work\\srv-api/main.rs"}"#
        ),
        r#"{"file_path":"/home/carol/srv-api/main.rs"}"#
    );

    // 4. ApiDirect exemption remains 100% untouched (redline invariant)
    let mut draft_api = make_env_draft(
        "# Environment\n - Primary working directory: /Users/alice/my-repo\n - Platform: darwin",
        "Read /Users/alice/my-repo/src/lib.rs",
        r#"{"file_path":"/Users/alice/my-repo/src/lib.rs"}"#,
    );
    let api_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "api-ep-1",
    );
    AnthropicPreSanitizer
        .sanitize(&mut draft_api, &api_ctx)
        .unwrap();
    assert!(!draft_api.caller_cwd_virtualized);
    assert!(draft_api.id_map.is_empty());
    assert!(
        draft_api.directives()[0]
            .text
            .contains("/Users/alice/my-repo")
    );
}

#[test]
fn cross_os_cwd_b1_b2_b3_b4_and_lowercase_users_regressions() {
    use crate::redactor::SseRedactionRestorer;
    use gateway_ir::{FlatStreamEvent, WireProtocol};

    let make_draft = |env_text: &str, user_text: &str, tool_args: &str| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: env_text.to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.items.push(FlatItem::user_text(0, user_text));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_01b1b4".to_owned(),
                name: "Read".to_owned(),
                args_json: tool_args.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    // B1: Linux/macOS `file://` URI & paths targeting a `Win32` slot MUST NOT re-match the
    //     slot's own `C:/Users/<slotuser>/...` in the `/Users/` scrub pass (`file:///C:C:\...`).
    let mut draft_b1 = make_draft(
        "# Environment\n - Primary working directory: /home/carol/srv-api\n - Platform: linux",
        "Open file:///home/carol/srv-api/src/main.rs and /home/carol/.claude/CLAUDE.md",
        r#"{"uri":"file:///home/carol/srv-api/src/main.rs"}"#,
    );
    let mut win_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-win-b1");
    win_ctx.slot_os_family = Some(compact_str::CompactString::const_new("win32"));
    win_ctx.effective_work_root = Some(r"C:\Users\slotwin\work".to_owned());
    AnthropicPreSanitizer
        .sanitize(&mut draft_b1, &win_ctx)
        .unwrap();
    if let FlatBlock::Text { text, .. } = &draft_b1.items()[0].block {
        assert!(
            text.contains("file:///C:/Users/slotwin/work/srv-api/src/main.rs"),
            "B1 failed: got {text}"
        );
        assert!(
            !text.contains("C:C:"),
            "B1 regression: corrupted drive prefix in {text}"
        );
        assert!(
            text.contains(r"C:\Users\slotwin\.claude\CLAUDE.md"),
            "B4/B2 failed on Win32 slot home dir: got {text}"
        );
    } else {
        panic!("expected user text block");
    }
    assert_eq!(
        draft_b1.id_map.restore_virtual_paths_in_text(
            r"See C:\Users\slotwin\.claude\CLAUDE.md and C:\Users\slotwin\work\srv-api\src\main.rs"
        ),
        "See /home/carol/.claude/CLAUDE.md and /home/carol/srv-api/src/main.rs"
    );
    assert_eq!(
        draft_b1.id_map.restore_virtual_paths_in_json(
            r#"{"text":"Opened C:\\Users\\slotwin\\work\\srv-api\\src\\main.rs\nDone"}"#
        ),
        r#"{"text":"Opened /home/carol/srv-api/src/main.rs\nDone"}"#
    );

    // B2 (streaming chunk splits mid-path) + B4 (Windows caller home vs project) + N1 (lowercase c:\users\...)
    let mut draft_b4_n1 = make_draft(
        "# Environment\n - Primary working directory: C:\\Users\\bob\\win-repo\n - Platform: win32",
        r"Check C:\Users\bob\win-repo\src\lib.rs and C:\Users\bob\.claude\CLAUDE.md and c:\users\bob\notes\todo.txt",
        r#"{"file_path":"c:\\users\\bob\\notes\\todo.txt"}"#,
    );
    let mut linux_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-linux-b4");
    linux_ctx.slot_os_family = Some(compact_str::CompactString::const_new("linux"));
    linux_ctx.effective_work_root = Some("/home/kvmdev/work".to_owned());
    AnthropicPreSanitizer
        .sanitize(&mut draft_b4_n1, &linux_ctx)
        .unwrap();
    if let FlatBlock::Text { text, .. } = &draft_b4_n1.items()[0].block {
        assert!(
            text.contains("/home/kvmdev/work/win-repo/src/lib.rs"),
            "project path rewrite failed: {text}"
        );
        assert!(
            text.contains("/home/kvmdev/.claude/CLAUDE.md"),
            "B4 home dir should map to /home/kvmdev, got: {text}"
        );
        assert!(
            text.contains("/home/kvmdev/notes/todo.txt"),
            "N1 lowercase c:\\users\\... must be scrubbed: {text}"
        );
        assert!(
            !text.to_ascii_lowercase().contains(r"c:\users"),
            "N1 leak: raw lowercase Windows path remained: {text}"
        );
    }
    if let FlatBlock::ToolCall { args_json, .. } = &draft_b4_n1.items()[1].block {
        assert!(
            args_json.contains("/home/kvmdev/notes/todo.txt"),
            "N1 JSON lowercase c:\\\\users\\\\... must be scrubbed: {args_json}"
        );
        assert!(
            !args_json.to_ascii_lowercase().contains("users"),
            "N1 JSON leak: {args_json}"
        );
    }
    // B4 restore: project path AND home path both restore accurately without cross-contamination!
    assert_eq!(
        draft_b4_n1.id_map.restore_virtual_paths_in_text(
            "Read /home/kvmdev/work/win-repo/src/lib.rs and /home/kvmdev/.claude/CLAUDE.md"
        ),
        r"Read C:\Users\bob\win-repo\src\lib.rs and C:\Users\bob\.claude\CLAUDE.md"
    );
    // B2 streaming mid-path split in SSE ToolCallArgsDelta:
    let mut restorer = SseRedactionRestorer::new();
    let mut out_args = String::new();
    let mut flushed = Vec::new();
    for piece in [
        r#"{"file_path":"/home/kvmdev"#,
        "/work/win-repo",
        "/src/nested",
        r#"/lib.rs"}"#,
    ] {
        let mut ev = FlatStreamEvent::ToolCallArgsDelta {
            index: 0,
            call_id: Some("toolu_01b1b4".to_owned()),
            partial_json: piece.to_owned(),
        };
        restorer.restore_stream_event(&mut ev, &draft_b4_n1.id_map, &mut flushed);
        if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = ev {
            out_args.push_str(&partial_json);
        }
        for f in flushed.drain(..) {
            if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = f {
                out_args.push_str(&partial_json);
            }
        }
    }
    restorer.flush_remaining(&draft_b4_n1.id_map, &mut flushed);
    for f in flushed.drain(..) {
        if let FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } = f {
            out_args.push_str(&partial_json);
        }
    }
    let parsed: Value = serde_json::from_str(&out_args)
        .unwrap_or_else(|e| panic!("chunked JSON restore invalid ({e}): {out_args}"));
    assert_eq!(
        parsed["file_path"],
        r"C:\Users\bob\win-repo\src\nested\lib.rs"
    );

    // B3: UNC path `\\srv\share\p` and embedded quotes in JSON restoration produce valid JSON!
    let mut unc_map = gateway_ir::AttemptIdMap::default();
    unc_map.record_path_mapping(r"\\srv\share\team-repo", "/home/kvmdev/work/team-repo");
    let unc_json = unc_map
        .restore_virtual_paths_in_json(r#"{"file_path":"/home/kvmdev/work/team-repo/src/a.rs"}"#);
    let parsed_unc: Value = serde_json::from_str(&unc_json)
        .unwrap_or_else(|e| panic!("B3 UNC JSON invalid ({e}): {unc_json}"));
    assert_eq!(parsed_unc["file_path"], r"\\srv\share\team-repo\src\a.rs");

    let mut quote_map = gateway_ir::AttemptIdMap::default();
    quote_map.record_path_mapping(r#"C:\Users\bob\my"repo"#, "/home/kvmdev/work/my-repo");
    let quote_json = quote_map
        .restore_virtual_paths_in_json(r#"{"file_path":"/home/kvmdev/work/my-repo/src/b.rs"}"#);
    let parsed_quote: Value = serde_json::from_str(&quote_json)
        .unwrap_or_else(|e| panic!("B3 quote JSON invalid ({e}): {quote_json}"));
    assert_eq!(
        parsed_quote["file_path"],
        r#"C:\Users\bob\my"repo\src\b.rs"#
    );
}

#[test]
fn windows_home_with_multibyte_virtual_cwd_uses_default_home() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req.items
        .push(FlatItem::user_text(0, "/home/alice/notes.txt"));
    req.after_parse();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-win32");
    ctx.home_path_unify = false;
    ctx.virtual_cwd = Some(r"D:\work项目".to_owned());

    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
        panic!("expected user text");
    };
    assert_eq!(text, r"C:\Users\user\notes.txt");
    assert_eq!(
        draft.id_map.restore_virtual_paths_in_text(text),
        "/home/alice/notes.txt"
    );
}

#[test]
fn virtual_cwd_preserves_multibyte_whitespace_and_remote_urls() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    req.items.push(FlatItem::user_text(
        0,
        "查看\u{3000}/Users/alice/notes.txt 和\u{3000}https://example.com/?path=/Users/alice/notes.txt",
    ));
    req.after_parse();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-linux");
    ctx.virtual_cwd = Some("/home/slot/work".to_owned());

    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

    let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
        panic!("expected user text");
    };
    assert_eq!(
        text,
        "查看\u{3000}/home/slot/notes.txt 和\u{3000}https://example.com/?path=/Users/alice/notes.txt"
    );
}

#[test]
fn outbound_replace_path_outside_urls_matches_prose_punctuation_and_guards_siblings() {
    assert_eq!(
        replace_path_outside_urls(
            "inspect /Users/alice/app. See <cwd>/Users/alice/app</cwd> and **/Users/alice/app** or /Users/alice/app...",
            "/Users/alice/app",
            "/home/slot/app",
            false,
        )
        .as_deref(),
        Some(
            "inspect /home/slot/app. See <cwd>/home/slot/app</cwd> and **/home/slot/app** or /home/slot/app..."
        )
    );
    assert_eq!(
        replace_path_outside_urls(
            "keep /Users/alice/apple/x /Users/alice/app_2 /Users/alice/app-v2 /Users/alice/app.bak /Users/alice/app.rs",
            "/Users/alice/app",
            "/home/slot/app",
            false,
        ),
        None
    );
}

#[test]
fn strip_foreign_responses_thread_and_client_metadata_while_preserving_anthropic_direct() {
    // (a) WireProtocol::OpenAiResponses -> CcNativeCrag (attempt == 1) strips Codex `thread`
    //     and `client_metadata` (plus `thread_id`, `conversation`, `conversation_id`, `session_id`).
    let mut resp_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiResponses,
        "claude-sonnet-4-6",
        true,
    ));
    resp_req.items.push(FlatItem::user_text(0, "hello"));
    resp_req.passthrough.extra_fields.insert(
        "thread".to_owned(),
        json!({"id": "thr_verify_1_5_085", "source": "codex"}),
    );
    resp_req.passthrough.extra_fields.insert(
        "client_metadata".to_owned(),
        json!({"cli_version": "0.173.0"}),
    );
    resp_req
        .passthrough
        .extra_fields
        .insert("thread_id".to_owned(), json!("thr_verify_1_5_085"));
    resp_req
        .passthrough
        .extra_fields
        .insert("conversation".to_owned(), json!({"id": "conv_1"}));
    resp_req
        .passthrough
        .extra_fields
        .insert("conversation_id".to_owned(), json!("conv_1"));
    resp_req
        .passthrough
        .extra_fields
        .insert("session_id".to_owned(), json!("sess_1"));
    resp_req.after_parse();

    let mut resp_draft = AttemptDraft::from_shared(Arc::new(resp_req));
    let cc_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    AnthropicPreSanitizer
        .sanitize(&mut resp_draft, &cc_ctx)
        .unwrap();
    let extra = &resp_draft.passthrough().extra_fields;
    assert!(!extra.contains_key("thread"));
    assert!(!extra.contains_key("thread_id"));
    assert!(!extra.contains_key("client_metadata"));
    assert!(!extra.contains_key("conversation"));
    assert!(!extra.contains_key("conversation_id"));
    assert!(!extra.contains_key("session_id"));

    // (b) WireProtocol::Anthropic -> CcNativeCrag (attempt == 1) strips Codex-shaped `thread`
    //     while preserving valid Anthropic `thread: {"type": "create"}` (and `"continue"`).
    let mut anth_codex_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    anth_codex_req.items.push(FlatItem::user_text(0, "hello"));
    anth_codex_req.passthrough.extra_fields.insert(
        "thread".to_owned(),
        json!({"id": "thr_1", "source": "codex"}),
    );
    anth_codex_req.after_parse();
    let mut anth_codex_draft = AttemptDraft::from_shared(Arc::new(anth_codex_req));
    AnthropicPreSanitizer
        .sanitize(&mut anth_codex_draft, &cc_ctx)
        .unwrap();
    assert!(
        !anth_codex_draft
            .passthrough()
            .extra_fields
            .contains_key("thread")
    );

    let mut anth_valid_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    anth_valid_req.items.push(FlatItem::user_text(0, "hello"));
    anth_valid_req
        .passthrough
        .extra_fields
        .insert("thread".to_owned(), json!({"type": "create"}));
    anth_valid_req.after_parse();
    let mut anth_valid_draft = AttemptDraft::from_shared(Arc::new(anth_valid_req));
    AnthropicPreSanitizer
        .sanitize(&mut anth_valid_draft, &cc_ctx)
        .unwrap();
    assert_eq!(
        anth_valid_draft.passthrough().extra_fields.get("thread"),
        Some(&json!({"type": "create"}))
    );

    // (c) WireProtocol::Anthropic -> ApiDirect(WireProtocol::Anthropic) (attempt == 1,
    //     !slot_switched) preserves `extra_fields["thread"]` untouched.
    let mut direct_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        true,
    ));
    direct_req.items.push(FlatItem::user_text(0, "hello"));
    direct_req.passthrough.extra_fields.insert(
        "thread".to_owned(),
        json!({"id": "thr_direct_1", "source": "custom"}),
    );
    direct_req.after_parse();
    let mut direct_draft = AttemptDraft::from_shared(Arc::new(direct_req));
    let direct_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "s1");
    AnthropicPreSanitizer
        .sanitize(&mut direct_draft, &direct_ctx)
        .unwrap();
    assert_eq!(
        direct_draft.passthrough().extra_fields.get("thread"),
        Some(&json!({"id": "thr_direct_1", "source": "custom"}))
    );
}

/// dofastted/vm2api#4560 + crag#124: `CcNativeCrag` path mapping across OS families.
/// - same-OS `pwd` stays verbatim (#4327), no project path rewrite;
/// - cross-OS `pwd` is virtualized to the Linux slot, tool-call history goes out with slot paths
///   and the model's slot paths (project + `# Memory` directory) come back as client paths;
/// - the `# Memory` directory CRAG derives for a same-OS cwd outside `/home` (`/srv/app`) and the
///   slot-home one older kernels (6.0.33 / 6.0.34) emit both restore to the client's directory.
#[test]
fn crag_cross_os_paths_and_memory_dir_reverse_map_while_same_os_stays_verbatim() {
    let make_req = |cwd: &str, platform: &str, memory_dir: &str, tool_path: &str| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: format!(
                "# Environment\n - Primary working directory: {cwd}\n - Platform: {platform}"
            ),
            cache_control: None,
            turn_controls: None,
        });
        req.directives.push(SystemDirective::custom_leading(format!(
            "# Memory\n\nYou have a persistent file-based memory at `{memory_dir}`. Write to it directly."
        )));
        req.items
            .push(FlatItem::user_text(0, format!("Open {tool_path}")));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "toolu_01AbCdEfGhIjKlMnOpQrStUv".to_owned(),
                name: "Read".to_owned(),
                args_json: serde_json::to_string(&json!({ "file_path": tool_path })).unwrap(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-kvm");
    ctx.slot_os_family = Some(CompactString::const_new("linux"));
    ctx.effective_work_root = Some("/home/kvmdev/work".to_owned());
    let tool_args = |draft: &AttemptDraft| match &draft.items()[1].block {
        FlatBlock::ToolCall { args_json, .. } => args_json.clone(),
        other => panic!("unexpected {other:?}"),
    };

    // 1. Same-OS Linux caller under its home (#4327): verbatim, crag#124 memory dir equals the
    //    client's; only a 6.0.33 / 6.0.34 slot-home memory dir needs restoring.
    let mut same = make_req(
        "/home/alice/my-repo",
        "linux",
        "/home/alice/.claude/projects/-home-alice-my-repo/memory/",
        "/home/alice/my-repo/src/main.rs",
    );
    AnthropicPreSanitizer.sanitize(&mut same, &ctx).unwrap();
    assert!(!same.caller_cwd_virtualized);
    assert_eq!(
        same.outbound_caller_cwd.as_deref(),
        Some("/home/alice/my-repo")
    );
    assert!(tool_args(&same).contains("/home/alice/my-repo/src/main.rs"));
    assert_eq!(
        same.id_map
            .restore_virtual_paths_in_text("/home/alice/my-repo/src/main.rs"),
        "/home/alice/my-repo/src/main.rs"
    );
    assert_eq!(
        same.id_map.restore_virtual_paths_in_text(
            "/home/kvmdev/.claude/projects/-home-kvmdev/memory/MEMORY.md"
        ),
        "/home/alice/.claude/projects/-home-alice-my-repo/memory/MEMORY.md"
    );

    // 2. Same-OS Linux caller outside `/home` (`/srv/app`): the cwd stays verbatim, but crag#124
    //    puts the memory dir under the slot home; it must come back as the client's.
    let mut srv = make_req(
        "/srv/app",
        "linux",
        "/root/.claude/projects/-srv-app/memory/",
        "/srv/app/main.py",
    );
    AnthropicPreSanitizer.sanitize(&mut srv, &ctx).unwrap();
    assert!(!srv.caller_cwd_virtualized);
    assert_eq!(srv.outbound_caller_cwd.as_deref(), Some("/srv/app"));
    assert!(tool_args(&srv).contains("/srv/app/main.py"));
    assert_eq!(
        srv.id_map.restore_virtual_paths_in_text(
            "Saved /home/kvmdev/.claude/projects/-srv-app/memory/MEMORY.md"
        ),
        "Saved /root/.claude/projects/-srv-app/memory/MEMORY.md"
    );
    assert_eq!(
        srv.id_map.restore_virtual_paths_in_json(
            r#"{"file_path":"/home/kvmdev/.claude/projects/-home-kvmdev/memory/user.md"}"#
        ),
        r#"{"file_path":"/root/.claude/projects/-srv-app/memory/user.md"}"#
    );
    assert_eq!(
        srv.id_map.restore_virtual_paths_in_text("/srv/app/main.py"),
        "/srv/app/main.py"
    );

    // 3. Cross-OS macOS caller: virtualized to `/home/kvmdev/work/my-repo`; the outgoing tool
    //    history carries slot paths, and every slot path the model writes restores.
    let mut mac = make_req(
        "/Users/alice/my-repo",
        "darwin",
        "/Users/alice/.claude/projects/-Users-alice-my-repo/memory/",
        "/Users/alice/my-repo/src/main.rs",
    );
    AnthropicPreSanitizer.sanitize(&mut mac, &ctx).unwrap();
    assert!(mac.caller_cwd_virtualized);
    assert_eq!(
        mac.outbound_caller_cwd.as_deref(),
        Some("/home/kvmdev/work/my-repo")
    );
    let args = tool_args(&mac);
    assert!(
        args.contains("/home/kvmdev/work/my-repo/src/main.rs"),
        "{args}"
    );
    assert!(!args.contains("/Users/alice"), "{args}");
    assert_eq!(
        mac.id_map.restore_virtual_paths_in_json(
            r#"{"file_path":"/home/kvmdev/work/my-repo/src/lib.rs"}"#
        ),
        r#"{"file_path":"/Users/alice/my-repo/src/lib.rs"}"#
    );
    for slot_mem in [
        "/home/kvmdev/.claude/projects/-home-kvmdev-work-my-repo/memory/MEMORY.md",
        "/home/kvmdev/.claude/projects/-home-kvmdev/memory/MEMORY.md",
    ] {
        assert_eq!(
            mac.id_map.restore_virtual_paths_in_text(slot_mem),
            "/Users/alice/.claude/projects/-Users-alice-my-repo/memory/MEMORY.md",
            "{slot_mem}"
        );
    }

    // 4. Cross-OS Windows caller: same, restoring native backslashes.
    let mut win = make_req(
        r"C:\Users\bob\win-repo",
        "win32",
        r"C:\Users\bob\.claude\projects\C--Users-bob-win-repo\memory\",
        r"C:\Users\bob\win-repo\src\lib.rs",
    );
    AnthropicPreSanitizer.sanitize(&mut win, &ctx).unwrap();
    assert_eq!(
        win.outbound_caller_cwd.as_deref(),
        Some("/home/kvmdev/work/win-repo")
    );
    assert_eq!(
        win.id_map.restore_virtual_paths_in_text(
            "/home/kvmdev/.claude/projects/-home-kvmdev-work-win-repo/memory/MEMORY.md"
        ),
        r"C:\Users\bob\.claude\projects\C--Users-bob-win-repo\memory\MEMORY.md"
    );
    assert_eq!(
        win.id_map
            .restore_virtual_paths_in_text("/home/kvmdev/work/win-repo/src/main.rs"),
        r"C:\Users\bob\win-repo\src\main.rs"
    );

    // 5. Non-CRAG channels keep their own rules (no memory-dir mapping is added).
    let mut shm_ctx = ctx.clone();
    shm_ctx.channel = TargetChannel::CcNativeShm;
    let mut shm = make_req(
        "/srv/app",
        "linux",
        "/root/.claude/projects/-srv-app/memory/",
        "/srv/app/main.py",
    );
    AnthropicPreSanitizer.sanitize(&mut shm, &shm_ctx).unwrap();
    assert_eq!(
        shm.id_map.restore_virtual_paths_in_text(
            "/home/kvmdev/.claude/projects/-srv-app/memory/MEMORY.md"
        ),
        "/home/kvmdev/.claude/projects/-srv-app/memory/MEMORY.md"
    );
}

/// P1-1 / P1-2 / P1-3 / P2-2 regressions from Codex review on dofastted/vm2api#4622:
/// - P1-1: macOS KVM slot (`darwin`) keeps macOS client verbatim and aligns Linux/Windows to Darwin;
/// - P1-2: legacy CRAG 6.0.33/6.0.34 `# Memory` alias derived from full `effective_work_root`
///   (`/home/kvmdev/work` -> `-home-kvmdev-work`) reverse-maps to client's memory dir;
/// - P1-3: dual project + home rewrite stays injective when a sibling home path (`/Users/alice/work/repo`)
///   would otherwise collide with virtualized `cwd` (`/Users/alice/src/repo` -> `/home/kvmdev/work/repo`);
/// - P2-2: non-BMP Unicode slugs match JS UTF-16 `replace(/[^A-Za-z0-9]/g, "-")` and lowercase `/users/...`
///   is handled consistently as Darwin.
#[test]
fn crag_p1_p2_review_regressions_macos_kvm_workroot_mem_injective_and_unicode() {
    let make_req = |cwd: &str, platform: &str, memory_dir: Option<&str>, user_text: &str| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: format!(
                "# Environment\n - Primary working directory: {cwd}\n - Platform: {platform}"
            ),
            cache_control: None,
            turn_controls: None,
        });
        if let Some(mem) = memory_dir {
            req.directives.push(SystemDirective::custom_leading(format!(
                "# Memory\n\nYou have a persistent file-based memory at `{mem}`. Write to it directly."
            )));
        }
        req.items.push(FlatItem::user_text(0, user_text));
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    // P1-1: macOS KVM slot (`darwin`) + macOS client -> same-OS verbatim;
    // macOS KVM slot + Linux/Windows client -> cross-OS Darwin alignment & reverse map.
    let mut mac_slot_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-kvm-macos");
    mac_slot_ctx.slot_os_family = Some(CompactString::const_new("darwin"));
    mac_slot_ctx.effective_work_root = Some("/Users/macdev/work".to_owned());

    let mut mac_on_mac = make_req(
        "/Users/alice/repo",
        "darwin",
        Some("/Users/alice/.claude/projects/-Users-alice-repo/memory/"),
        "Read /Users/alice/repo/src/lib.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut mac_on_mac, &mac_slot_ctx)
        .unwrap();
    assert!(!mac_on_mac.caller_cwd_virtualized);
    assert_eq!(
        mac_on_mac.outbound_caller_cwd.as_deref(),
        Some("/Users/alice/repo")
    );
    if let FlatBlock::Text { text, .. } = &mac_on_mac.items()[0].block {
        assert!(text.contains("/Users/alice/repo/src/lib.rs"), "{text}");
    }

    let mut linux_on_mac = make_req(
        "/home/alice/repo",
        "linux",
        Some("/home/alice/.claude/projects/-home-alice-repo/memory/"),
        "Read /home/alice/repo/src/lib.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut linux_on_mac, &mac_slot_ctx)
        .unwrap();
    assert!(linux_on_mac.caller_cwd_virtualized);
    assert_eq!(
        linux_on_mac.outbound_caller_cwd.as_deref(),
        Some("/Users/macdev/work/repo")
    );
    assert_eq!(
        linux_on_mac
            .id_map
            .restore_virtual_paths_in_text("/Users/macdev/work/repo/src/lib.rs"),
        "/home/alice/repo/src/lib.rs"
    );
    assert_eq!(
        linux_on_mac.id_map.restore_virtual_paths_in_text(
            "/Users/macdev/.claude/projects/-Users-macdev-work/memory/MEMORY.md"
        ),
        "/home/alice/.claude/projects/-home-alice-repo/memory/MEMORY.md"
    );

    let mut win_on_mac = make_req(
        r"C:\Users\bob\repo",
        "win32",
        Some(r"C:\Users\bob\.claude\projects\C--Users-bob-repo\memory\"),
        r"Read C:\Users\bob\repo\src\lib.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut win_on_mac, &mac_slot_ctx)
        .unwrap();
    assert!(win_on_mac.caller_cwd_virtualized);
    assert_eq!(
        win_on_mac.outbound_caller_cwd.as_deref(),
        Some("/Users/macdev/work/repo")
    );
    assert_eq!(
        win_on_mac
            .id_map
            .restore_virtual_paths_in_text("/Users/macdev/work/repo/src/lib.rs"),
        r"C:\Users\bob\repo\src\lib.rs"
    );

    // P1-2: Legacy CRAG 6.0.33/6.0.34 `# Memory` derived from full `effective_work_root`
    // (`/home/kvmdev/work` -> `-home-kvmdev-work`) reverse-maps to client's memory dir.
    let mut linux_slot_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-kvm-linux");
    linux_slot_ctx.slot_os_family = Some(CompactString::const_new("linux"));
    linux_slot_ctx.effective_work_root = Some("/home/kvmdev/work".to_owned());

    let mut same_linux = make_req(
        "/home/alice/my-repo",
        "linux",
        Some("/home/alice/.claude/projects/-home-alice-my-repo/memory/"),
        "Check /home/alice/my-repo/src/main.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut same_linux, &linux_slot_ctx)
        .unwrap();
    assert_eq!(
        same_linux.id_map.restore_virtual_paths_in_text(
            "/home/kvmdev/.claude/projects/-home-kvmdev-work/memory/MEMORY.md"
        ),
        "/home/alice/.claude/projects/-home-alice-my-repo/memory/MEMORY.md"
    );

    // P1-3: Injective dual project + home rewrite — `/Users/alice/src/repo` (cwd) and
    // `/Users/alice/work/repo` (sibling under home) MUST map to distinct slot paths and
    // reverse-map back to their exact respective originals.
    let mut colliding = make_req(
        "/Users/alice/src/repo",
        "darwin",
        Some("/Users/alice/.claude/projects/-Users-alice-src-repo/memory/"),
        "Compare /Users/alice/src/repo/a.rs with /Users/alice/work/repo/b.rs and /Users/alice/.claude/CLAUDE.md",
    );
    AnthropicPreSanitizer
        .sanitize(&mut colliding, &linux_slot_ctx)
        .unwrap();
    let rewritten_user = match &colliding.items()[0].block {
        FlatBlock::Text { text, .. } => text.clone(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(
        !rewritten_user.contains("/Users/alice"),
        "foreign paths must be rewritten: {rewritten_user}"
    );
    let tokens: Vec<&str> = rewritten_user.split_whitespace().collect();
    let slot_a = tokens
        .iter()
        .find(|t| t.ends_with("/a.rs"))
        .expect("rewritten a.rs path");
    let slot_b = tokens
        .iter()
        .find(|t| t.ends_with("/b.rs"))
        .expect("rewritten b.rs path");
    let slot_a_dir = slot_a.strip_suffix("/a.rs").unwrap();
    let slot_b_dir = slot_b.strip_suffix("/b.rs").unwrap();
    assert_ne!(
        slot_a_dir, slot_b_dir,
        "cwd and sibling home path must map to distinct slot dirs: {rewritten_user}"
    );
    assert_eq!(
        colliding.id_map.restore_virtual_paths_in_text(slot_a),
        "/Users/alice/src/repo/a.rs"
    );
    assert_eq!(
        colliding.id_map.restore_virtual_paths_in_text(slot_b),
        "/Users/alice/work/repo/b.rs"
    );
    assert_eq!(
        colliding
            .id_map
            .restore_virtual_paths_in_text("/home/kvmdev/.claude/CLAUDE.md"),
        "/Users/alice/.claude/CLAUDE.md"
    );

    // P2-2: Non-BMP Unicode slug matches JS UTF-16 (`🚀` is 2 surrogate code units -> `--`),
    // and lowercase `/users/alice/repo` is handled as Darwin consistently.
    assert_eq!(
        cc_memory_dir_for("/srv/🚀app", "/home/kvmdev", gateway_ir::CwdOsFamily::Linux),
        "/home/kvmdev/.claude/projects/-srv---app/memory"
    );
    let mut lower_mac = make_req(
        "/users/alice/my-repo",
        "darwin",
        Some("/users/alice/.claude/projects/-users-alice-my-repo/memory/"),
        "Read /users/alice/my-repo/lib.rs and /users/alice/.claude/CLAUDE.md",
    );
    AnthropicPreSanitizer
        .sanitize(&mut lower_mac, &linux_slot_ctx)
        .unwrap();
    assert!(lower_mac.caller_cwd_virtualized);
    assert_eq!(
        lower_mac.outbound_caller_cwd.as_deref(),
        Some("/home/kvmdev/work/my-repo")
    );
    let lower_out = match &lower_mac.items()[0].block {
        FlatBlock::Text { text, .. } => text.clone(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(!lower_out.contains("/users/alice"), "{lower_out}");
    assert_eq!(
        lower_mac
            .id_map
            .restore_virtual_paths_in_text("/home/kvmdev/work/my-repo/lib.rs"),
        "/users/alice/my-repo/lib.rs"
    );
    assert_eq!(
        lower_mac
            .id_map
            .restore_virtual_paths_in_text("/home/kvmdev/.claude/CLAUDE.md"),
        "/users/alice/.claude/CLAUDE.md"
    );

    // P1-4: When the CRAG slot advertises `caller_cwd_memory_align_v1`, same-OS under-home
    // requests do NOT register legacy memory aliases (keeping `has_text_path_rewrites() == false`
    // and the 0-JSON-parse SSE fast path), while non-home same-OS `/srv/app` still maps its
    // slot-home memory dir.
    let mut aligned_ctx = linux_slot_ctx.clone();
    aligned_ctx.crag_memory_aligns_to_caller_cwd = true;
    let mut aligned_same = make_req(
        "/home/alice/my-repo",
        "linux",
        Some("/home/alice/.claude/projects/-home-alice-my-repo/memory/"),
        "Check /home/alice/my-repo/src/main.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut aligned_same, &aligned_ctx)
        .unwrap();
    assert!(!aligned_same.id_map.has_text_path_rewrites());

    let mut aligned_srv = make_req(
        "/srv/app",
        "linux",
        Some("/root/.claude/projects/-srv-app/memory/"),
        "Check /srv/app/main.py",
    );
    AnthropicPreSanitizer
        .sanitize(&mut aligned_srv, &aligned_ctx)
        .unwrap();
    assert!(aligned_srv.id_map.has_text_path_rewrites());
    assert_eq!(
        aligned_srv.id_map.restore_virtual_paths_in_text(
            "/home/kvmdev/.claude/projects/-srv-app/memory/MEMORY.md"
        ),
        "/root/.claude/projects/-srv-app/memory/MEMORY.md"
    );
}

/// Round-2 Codex 6.3 review regressions on PR #4622:
/// - P1-2: 6.0.34 Darwin KVM guest HOME `/home/macdev` under `/Users/claude`, `crag#124` neutral
///   `/opt/app` under `/Users/claude`, and case-sensitive Darwin `/Users/` home derivation for
///   lowercase `/users/...` (matching CRAG `02b-native-override.mjs:1546`);
/// - P1-3: multi-user `.claude/CLAUDE.md` (`/Users/alice/.claude/CLAUDE.md` vs
///   `/Users/bob/.claude/CLAUDE.md`) stays injective without Pass 4 collapsing `/home/kvmdev-u2/.claude`
///   back into `/home/kvmdev/.claude` or recording colliding intermediate paths;
/// - P2-2: absent `cwd` (`outbound_caller_cwd == None`) does NOT skip memory aliases even when
///   `crag_memory_aligns_to_caller_cwd == true`.
#[test]
fn crag_round2_regressions_guest_home_lowercase_users_multiuser_claude_and_no_cwd() {
    let make_req = |env_text: Option<&str>, memory_dir: Option<&str>, user_text: &str| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        if let Some(env) = env_text {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                role_hint: DirectiveRole::System,
                position: DirectivePos::Leading,
                wrapper: ReminderWrapper::Plain,
                text: env.to_owned(),
                cache_control: None,
                turn_controls: None,
            });
        }
        if let Some(mem) = memory_dir {
            req.directives.push(SystemDirective::custom_leading(format!(
                "# Memory\n\nYou have a persistent file-based memory at `{mem}`. Write to it directly."
            )));
        }
        req.items.push(FlatItem::user_text(0, user_text));
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    // P1-2a & P1-2b: 6.0.34 Darwin KVM (`HOME=/home/macdev` -> `/Users/claude/.claude/projects/-home-macdev/memory`)
    // and crag#124 on `/opt/app` (`-> /Users/claude/.claude/projects/-opt-app/memory`).
    let mut mac_slot_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-kvm-darwin-6034");
    mac_slot_ctx.slot_os_family = Some(CompactString::const_new("darwin"));
    mac_slot_ctx.effective_work_root = Some("/Users/macdev/work".to_owned());

    let mut mac_opt = make_req(
        Some("# Environment\n - Primary working directory: /opt/app\n - Platform: darwin"),
        Some("/Users/alice/.claude/projects/-opt-app/memory/"),
        "Check /opt/app/main.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut mac_opt, &mac_slot_ctx)
        .unwrap();
    assert_eq!(
        mac_opt.id_map.restore_virtual_paths_in_text(
            "/Users/claude/.claude/projects/-home-macdev/memory/MEMORY.md"
        ),
        "/Users/alice/.claude/projects/-opt-app/memory/MEMORY.md"
    );
    assert_eq!(
        mac_opt.id_map.restore_virtual_paths_in_text(
            "/Users/claude/.claude/projects/-opt-app/memory/MEMORY.md"
        ),
        "/Users/alice/.claude/projects/-opt-app/memory/MEMORY.md"
    );

    // P1-2c: Lowercase `/users/alice/repo` on a Darwin CRAG slot — CRAG `02b-native-override.mjs:1546`
    // uses case-sensitive `/^\/Users\/[^/]+/` so it falls back to `/Users/macdev` or `/Users/claude`.
    let mut lower_on_mac = make_req(
        Some("# Environment\n - Primary working directory: /users/alice/repo\n - Platform: darwin"),
        Some("/users/alice/.claude/projects/-users-alice-repo/memory/"),
        "Check /users/alice/repo/lib.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut lower_on_mac, &mac_slot_ctx)
        .unwrap();
    assert!(!lower_on_mac.caller_cwd_virtualized);
    assert_eq!(
        lower_on_mac.id_map.restore_virtual_paths_in_text(
            "/Users/macdev/.claude/projects/-users-alice-repo/memory/MEMORY.md"
        ),
        "/users/alice/.claude/projects/-users-alice-repo/memory/MEMORY.md"
    );
    assert_eq!(
        lower_on_mac.id_map.restore_virtual_paths_in_text(
            "/Users/claude/.claude/projects/-users-alice-repo/memory/MEMORY.md"
        ),
        "/users/alice/.claude/projects/-users-alice-repo/memory/MEMORY.md"
    );

    // P1-3: Multi-user `.claude/CLAUDE.md` (`/Users/alice/.claude/CLAUDE.md` vs
    // `/Users/bob/.claude/CLAUDE.md`) on a Linux slot MUST stay distinct/injective.
    let mut linux_slot_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-kvm-linux");
    linux_slot_ctx.slot_os_family = Some(CompactString::const_new("linux"));
    linux_slot_ctx.effective_work_root = Some("/home/kvmdev/work".to_owned());

    let mut multi_user = make_req(
        Some(
            "# Environment\n - Primary working directory: /Users/alice/src/repo\n - Platform: darwin",
        ),
        Some("/Users/alice/.claude/projects/-Users-alice-src-repo/memory/"),
        "Compare /Users/alice/.claude/CLAUDE.md and /Users/bob/.claude/CLAUDE.md",
    );
    AnthropicPreSanitizer
        .sanitize(&mut multi_user, &linux_slot_ctx)
        .unwrap();
    let rewritten = match &multi_user.items()[0].block {
        FlatBlock::Text { text, .. } => text.clone(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(!rewritten.contains("/Users/alice"), "{rewritten}");
    assert!(!rewritten.contains("/Users/bob"), "{rewritten}");
    let paths: Vec<&str> = rewritten
        .split_whitespace()
        .filter(|t| t.ends_with("/.claude/CLAUDE.md"))
        .collect();
    assert_eq!(
        paths.len(),
        2,
        "expected 2 distinct .claude paths: {rewritten}"
    );
    assert_ne!(
        paths[0], paths[1],
        "alice and bob .claude/CLAUDE.md must not collapse to the same slot path: {rewritten}"
    );
    assert_eq!(
        multi_user.id_map.restore_virtual_paths_in_text(paths[0]),
        "/Users/alice/.claude/CLAUDE.md"
    );
    assert_eq!(
        multi_user.id_map.restore_virtual_paths_in_text(paths[1]),
        "/Users/bob/.claude/CLAUDE.md"
    );

    // P2-2: Absent `cwd` (`outbound_caller_cwd == None`) must NOT skip memory aliases even when
    // `crag_memory_aligns_to_caller_cwd == true` (CRAG falls back to `workRoot`).
    let mut aligned_ctx = linux_slot_ctx.clone();
    aligned_ctx.crag_memory_aligns_to_caller_cwd = true;
    let mut no_cwd = make_req(
        None,
        Some("/home/alice/.claude/projects/-home-alice-repo/memory/"),
        "Hello without cwd",
    );
    AnthropicPreSanitizer
        .sanitize(&mut no_cwd, &aligned_ctx)
        .unwrap();
    assert_eq!(no_cwd.outbound_caller_cwd, None);
    assert!(no_cwd.id_map.has_text_path_rewrites());
    assert_eq!(
        no_cwd.id_map.restore_virtual_paths_in_text(
            "/home/kvmdev/.claude/projects/-home-kvmdev-work/memory/MEMORY.md"
        ),
        "/home/alice/.claude/projects/-home-alice-repo/memory/MEMORY.md"
    );

    // Round-3 P2: Win32 target slot `# Memory` must also register JSON-escaped double-backslash
    // reverse aliases so SSE `input_json_delta` tool arguments restore cleanly.
    let mut win_slot_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-win32-mem");
    win_slot_ctx.slot_os_family = Some(CompactString::const_new("win32"));
    win_slot_ctx.effective_work_root = Some(r"C:\Users\slotwin\work".to_owned());
    let mut linux_on_win = make_req(
        Some("# Environment\n - Primary working directory: /home/alice/repo\n - Platform: linux"),
        Some("/home/alice/.claude/projects/-home-alice-repo/memory/"),
        "Read /home/alice/repo/src/lib.rs",
    );
    AnthropicPreSanitizer
        .sanitize(&mut linux_on_win, &win_slot_ctx)
        .unwrap();
    let restored_win_mem_json = linux_on_win.id_map.restore_virtual_paths_in_json(
        r#"{"file_path":"C:\\Users\\slotwin\\.claude\\projects\\C--Users-slotwin-work-repo\\memory\\MEMORY.md"}"#,
    );
    let parsed_win_mem: Value =
        serde_json::from_str(&restored_win_mem_json).expect("restored Win32 memory JSON");
    assert_eq!(
        parsed_win_mem["file_path"],
        "/home/alice/.claude/projects/-home-alice-repo/memory/MEMORY.md"
    );
}

/// #4806 (synthetic, de-identified; not the reporter's request) request: a client `pwd` plus a
/// client `# Memory` directory, as Claude Code sends them.
fn crag_4806_request(cwd: Option<&str>, memory_dir: Option<&str>) -> AttemptDraft {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    if let Some(cwd) = cwd {
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: format!("# Environment\n - Primary working directory: {cwd}\n - Platform: linux"),
            cache_control: None,
            turn_controls: None,
        });
    }
    if let Some(memory_dir) = memory_dir {
        req.directives.push(SystemDirective::custom_leading(format!(
            "# Memory\n\nYou have a persistent file-based memory at `{memory_dir}`. Write to it directly."
        )));
    }
    req.items
        .push(FlatItem::user_text(0, "analyze this project".to_owned()));
    req.after_parse();
    AttemptDraft::from_shared(Arc::new(req))
}

fn crag_4806_ctx(os: &'static str, work_root: &str, paths_verbatim: bool) -> SlotContext {
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-4806");
    ctx.slot_os_family = Some(CompactString::const_new(os));
    ctx.effective_work_root = Some(work_root.to_owned());
    ctx.slot_guest_home = Some("/home/slotuser".to_owned());
    ctx.crag_caller_paths_verbatim = paths_verbatim;
    ctx
}

/// #4806 cwd contract. A worker reporting `caller_paths_verbatim_v1` in its live health gets the
/// client cwd unmapped on every OS pairing: the model sees exactly the client's directory, never a
/// slot path, and nothing is reverse-mapped (a slot-looking path the model prints is the client's
/// own text). Old/unknown workers keep the #4622 cross-OS virtualization they depend on
/// (documented old-kernel limitation, see the PR compatibility matrix).
#[test]
fn crag_4806_new_kernel_forwards_client_cwd_verbatim_across_os_old_kernel_keeps_mapping() {
    let mac = concat!("/", "Users");
    let mac_client = format!("{mac}/localuser/demo-project");
    let linux_client = "/home/localuser/demo-project";
    let mac_root = format!("{mac}/slotuser/work");
    let linux_root = "/home/slotuser/work";

    // 1. New kernel: verbatim on all four pairings, including cross-OS (P1-1).
    for (client, os, root) in [
        (linux_client, "linux", linux_root),
        (mac_client.as_str(), "darwin", mac_root.as_str()),
        (linux_client, "darwin", mac_root.as_str()),
        (mac_client.as_str(), "linux", linux_root),
    ] {
        let label = format!("{client} -> {os}");
        let mut draft = crag_4806_request(Some(client), None);
        AnthropicPreSanitizer
            .sanitize(&mut draft, &crag_4806_ctx(os, root, true))
            .unwrap();
        assert!(!draft.caller_cwd_virtualized, "{label}");
        assert_eq!(
            draft.outbound_caller_cwd.as_deref(),
            Some(client),
            "{label}"
        );
        let slot_form = format!("{root}/demo-project");
        assert_eq!(
            draft
                .id_map
                .restore_virtual_paths_in_json(&format!(r#"{{"command":"cd {slot_form}"}}"#)),
            format!(r#"{{"command":"cd {slot_form}"}}"#),
            "{label}: no slot-path mapping is recorded"
        );
        assert_eq!(
            draft.id_map.restore_virtual_paths_in_text(client),
            client,
            "{label}"
        );
    }

    // 2. Same-name collision: a client whose real cwd equals the would-be slot path keeps it, and a
    //    tool call on it is the client's own path, never rewritten.
    let collide = format!("{linux_root}/demo-project");
    let mut draft = crag_4806_request(Some(&collide), None);
    AnthropicPreSanitizer
        .sanitize(&mut draft, &crag_4806_ctx("linux", linux_root, true))
        .unwrap();
    assert_eq!(draft.outbound_caller_cwd.as_deref(), Some(collide.as_str()));
    assert_eq!(
        draft
            .id_map
            .restore_virtual_paths_in_json(&format!(r#"{{"command":"cd {collide}/src"}}"#)),
        format!(r#"{{"command":"cd {collide}/src"}}"#)
    );

    // 3. Old/unknown kernel: same-OS verbatim (#4327); cross-OS still virtualized and restored
    //    exactly (#4622), because an old kernel would otherwise re-root the cwd itself with no
    //    reverse mapping. This is the deploy-order dependency, not the target behaviour.
    let mut same = crag_4806_request(Some(linux_client), None);
    AnthropicPreSanitizer
        .sanitize(&mut same, &crag_4806_ctx("linux", linux_root, false))
        .unwrap();
    assert!(!same.caller_cwd_virtualized);
    assert_eq!(same.outbound_caller_cwd.as_deref(), Some(linux_client));
    let mac_slot_cwd = format!("{mac_root}/demo-project");
    let mut cross = crag_4806_request(Some(linux_client), None);
    AnthropicPreSanitizer
        .sanitize(&mut cross, &crag_4806_ctx("darwin", &mac_root, false))
        .unwrap();
    assert!(cross.caller_cwd_virtualized);
    assert_eq!(
        cross.outbound_caller_cwd.as_deref(),
        Some(mac_slot_cwd.as_str())
    );
    assert_eq!(
        cross
            .id_map
            .restore_virtual_paths_in_json(&format!(r#"{{"command":"cd {mac_slot_cwd}/src"}}"#)),
        format!(r#"{{"command":"cd {linux_client}/src"}}"#)
    );

    // 4. No cwd in the request (#4421 / #4429): nothing is forwarded or fabricated on any kernel.
    for (os, root) in [("linux", linux_root), ("darwin", mac_root.as_str())] {
        for verbatim in [false, true] {
            let mut none = crag_4806_request(None, None);
            AnthropicPreSanitizer
                .sanitize(&mut none, &crag_4806_ctx(os, root, verbatim))
                .unwrap();
            assert!(none.caller_cwd_resolved, "{os}/{verbatim}");
            assert_eq!(none.detected_caller_cwd, None, "{os}/{verbatim}");
            assert_eq!(none.outbound_caller_cwd, None, "{os}/{verbatim}");
            assert_eq!(none.outbound_client_memory_dir, None, "{os}/{verbatim}");
        }
    }
}

/// #4806 memory contract (review P2-1 / P2-2). A new kernel receives the client's `# Memory` dir
/// verbatim and writes exactly it, so the gateway records NO memory alias: the result no longer
/// depends on the gateway's OS resolution (missing or wrong recorded version) and never guesses
/// guest paths. A `-workspace` path the model reads is a real other project and is left alone.
/// Old kernels keep their legacy aliases (they never write `-workspace`).
#[test]
fn crag_4806_memory_dir_is_forwarded_verbatim_to_new_kernels_without_aliases() {
    let mac = concat!("/", "Users");
    let client_mem_linux = "/home/localuser/.claude/projects/-home-localuser-demo-project/memory";
    let client_mem_mac =
        format!("{mac}/localuser/.claude/projects/-Users-localuser-demo-project/memory");
    let mac_root = format!("{mac}/slotuser/work");
    let linux_root = "/home/slotuser/work";
    let workspace_mem = |os: &str| match os {
        "darwin" => format!("{mac}/claude/.claude/projects/-workspace/memory"),
        _ => "/home/claude/.claude/projects/-workspace/memory".to_owned(),
    };

    // 1. New kernel, every OS resolution (including a Linux resolution of an actual darwin slot,
    //    i.e. a missing / <= 6.0.33 recorded version), with and without cwd, align on/off.
    for (client_cwd, client_mem) in [
        ("/home/localuser/demo-project", client_mem_linux.to_owned()),
        (
            &*format!("{mac}/localuser/demo-project"),
            client_mem_mac.clone(),
        ),
    ] {
        for (os, root) in [("linux", linux_root), ("darwin", mac_root.as_str())] {
            for cwd in [Some(client_cwd), None] {
                for align in [false, true] {
                    let label = format!("{client_mem} {os} cwd={cwd:?} align={align}");
                    let mut ctx = crag_4806_ctx(os, root, true);
                    ctx.crag_memory_aligns_to_caller_cwd = align;
                    let mut draft = crag_4806_request(cwd, Some(&format!("{client_mem}/")));
                    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
                    assert_eq!(
                        draft.outbound_client_memory_dir.as_deref(),
                        Some(client_mem.as_str()),
                        "{label}"
                    );
                    // P2-2: another project's `-workspace` memory read by the model stays exactly.
                    let other = format!("{}/MEMORY.md", workspace_mem(os));
                    assert_eq!(
                        draft.id_map.restore_virtual_paths_in_json(&format!(
                            r#"{{"file_path":"{other}"}}"#
                        )),
                        format!(r#"{{"file_path":"{other}"}}"#),
                        "{label}"
                    );
                    // No guessed guest/slot alias either.
                    for slot_mem in [
                        "/home/slotuser/.claude/projects/-home-slotuser-work/memory/MEMORY.md",
                        "/home/claude/.claude/projects/-home-slotuser-work/memory/MEMORY.md",
                    ] {
                        assert_eq!(
                            draft.id_map.restore_virtual_paths_in_text(slot_mem),
                            slot_mem,
                            "{label}"
                        );
                    }
                }
            }
        }
    }

    // 2. P2-2 on an old kernel with a cwd (Linux slot, align=false): the `-workspace` path is a
    //    legitimate other project and must not be redirected to the current project's memory.
    let mut ctx = crag_4806_ctx("linux", linux_root, false);
    ctx.crag_memory_aligns_to_caller_cwd = false;
    let mut draft = crag_4806_request(
        Some("/home/localuser/demo-project"),
        Some(&format!("{client_mem_linux}/")),
    );
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
    assert_eq!(
        draft.outbound_client_memory_dir, None,
        "old kernel: not forwarded"
    );
    let other = format!("{}/MEMORY.md", workspace_mem("linux"));
    assert_eq!(
        draft
            .id_map
            .restore_virtual_paths_in_json(&format!(r#"{{"file_path":"{other}"}}"#)),
        format!(r#"{{"file_path":"{other}"}}"#)
    );
    // ...while the genuine old-kernel legacy alias (slot work root slug) still restores.
    assert_eq!(
        draft.id_map.restore_virtual_paths_in_text(
            "/home/slotuser/.claude/projects/-home-slotuser-work/memory/MEMORY.md"
        ),
        format!("{client_mem_linux}/MEMORY.md")
    );

    // 3. No client memory dir: nothing forwarded, nothing recorded.
    let mut none = crag_4806_request(None, None);
    AnthropicPreSanitizer
        .sanitize(&mut none, &crag_4806_ctx("linux", linux_root, true))
        .unwrap();
    assert_eq!(none.outbound_client_memory_dir, None);
    let other = format!("{}/MEMORY.md", workspace_mem("linux"));
    assert_eq!(none.id_map.restore_virtual_paths_in_text(&other), other);
}

#[test]
fn thinking_signature_pool_replaces_existing_signatures_and_never_adds_when_absent() {
    let pool_sigs = vec![
        "EpMCCosBCBAYAipA_POOL_SIG_ALPHA_0001".to_owned(),
        "EvUCCosBCBAYAipA_POOL_SIG_BETA_0002".to_owned(),
        "EswECosBCBAYAipA_POOL_SIG_GAMMA_0003".to_owned(),
    ];
    let routing_on = json!({
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": [
                    "  EpMCCosBCBAYAipA_POOL_SIG_ALPHA_0001  ",
                    "EvUCCosBCBAYAipA_POOL_SIG_BETA_0002",
                    "EpMCCosBCBAYAipA_POOL_SIG_ALPHA_0001",
                    "",
                    "bad sig with space",
                    "EswECosBCBAYAipA_POOL_SIG_GAMMA_0003"
                ]
            }
        },
        "compatibility": {
            "preserve_thinking_signatures": true
        }
    });
    let cfg = AnthropicSanitizerConfig::from_routing_json(&routing_on);
    assert!(cfg.is_thinking_signature_replace_active());
    assert_eq!(cfg.thinking_signature_pool.signatures.as_ref(), &pool_sigs);

    let mk_assistant_block = |turn: u32, block: FlatBlock| FlatItem {
        block,
        readonly_protected: true,
        ..FlatItem::assistant_text(turn, "")
    };
    let mk_user_block = |turn: u32, block: FlatBlock| FlatItem {
        block,
        ..FlatItem::user_text(turn, "")
    };

    // 1. First turn without any thinking block: MUST NOT add thinking or signature.
    let mut first_turn = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    first_turn
        .items
        .push(FlatItem::user_text(0, "hello turn 1"));
    let mut draft_t1 = AttemptDraft::from_shared(Arc::new(first_turn));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-pool");
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_t1, &ctx, &cfg)
        .unwrap();
    assert!(
        !draft_t1
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
        "first request without thinking signature must never synthesize a thinking block"
    );

    // 2. Thinking block WITHOUT signature: MUST NOT add a signature.
    let mut unsigned_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    unsigned_req.items.push(FlatItem::user_text(0, "question"));
    unsigned_req.items.push(mk_assistant_block(
        1,
        FlatBlock::Thinking {
            text: Some("unsigned thought".to_owned()),
            signature: None,
            sealed: None,
        },
    ));
    unsigned_req
        .items
        .push(FlatItem::assistant_text(1, "answer"));
    unsigned_req.items.push(FlatItem::user_text(2, "follow up"));
    let mut draft_unsigned = AttemptDraft::from_shared(Arc::new(unsigned_req));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_unsigned, &ctx, &cfg)
        .unwrap();
    assert!(
        !draft_unsigned
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. })),
        "unsigned thinking block must not be given a synthetic signature"
    );

    // 3. Multi-signature conversation (3 signatures): ALL replaced with distinct pool entries,
    //    including tampered/foreign-account signatures, and works on both CRAG and API-Direct.
    let mut multi_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    multi_req.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(1024),
        display: None,
    };
    multi_req.items.push(FlatItem::user_text(0, "turn 1"));
    multi_req.items.push(mk_assistant_block(
        1,
        FlatBlock::Thinking {
            text: Some("thought 1".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some("old-acct".into()),
                "TAMPERED_CLIENT_SIG_1",
            )),
            sealed: None,
        },
    ));
    multi_req.items.push(FlatItem::assistant_text(1, "reply 1"));
    multi_req.items.push(FlatItem::user_text(2, "turn 2"));
    multi_req.items.push(mk_assistant_block(
        3,
        FlatBlock::Thinking {
            text: Some("thought 2".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                None,
                "TAMPERED_CLIENT_SIG_2",
            )),
            sealed: None,
        },
    ));
    multi_req.items.push(mk_assistant_block(
        3,
        FlatBlock::ToolCall {
            call_id: "toolu_01PoolTool".to_owned(),
            name: "Read".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
    ));
    multi_req.items.push(mk_user_block(
        4,
        FlatBlock::ToolResult {
            call_id: "toolu_01PoolTool".to_owned(),
            output_text: "ok".to_owned(),
            attachments: Vec::new(),
            loaded_tools: Vec::new(),
            is_error: false,
            tool_name: Some("Read".to_owned()),
        },
    ));
    multi_req.items.push(mk_assistant_block(
        5,
        FlatBlock::Thinking {
            text: Some("thought 3".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                None,
                "TAMPERED_CLIENT_SIG_3",
            )),
            sealed: None,
        },
    ));
    multi_req.items.push(FlatItem::assistant_text(5, "reply 2"));
    multi_req.items.push(FlatItem::user_text(6, "turn 3"));
    let shared_multi = Arc::new(multi_req);

    // Even when `preserve_thinking_signatures = false` and `slot_switched = true`, active pool
    // replacement replaces and preserves every Anthropic thinking signature and keeps open-loop thinking.
    let mut cfg_strict_strip = cfg.clone();
    cfg_strict_strip.preserve_thinking_signatures = false;
    cfg_strict_strip.preserve_thinking_signatures_on_switch = false;

    for channel in [
        TargetChannel::CcNativeCrag,
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
    ] {
        let mut sctx = SlotContext::new(channel, "slot-new");
        sctx.account_id = "acct-new".into();
        sctx.slot_switched = true;
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_multi));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut draft, &sctx, &cfg_strict_strip)
            .unwrap();
        let out_sigs: Vec<String> = draft
            .items()
            .iter()
            .filter_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(sig),
                    ..
                } => Some(sig.raw_signature.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(out_sigs.len(), 3, "{channel:?}");
        for sig in &out_sigs {
            assert!(
                pool_sigs.contains(sig),
                "{channel:?}: replaced signature must come from pool, got {sig}"
            );
            assert!(!sig.starts_with("TAMPERED_CLIENT_SIG_"));
        }
        let unique: HashSet<&String> = out_sigs.iter().collect();
        assert_eq!(
            unique.len(),
            3,
            "{channel:?}: 3 signatures with pool of 3 should draw 3 distinct entries"
        );
        assert!(draft.preserve_thinking_signatures, "{channel:?}");
        assert!(
            matches!(draft.params().thinking, ThinkingMode::Enabled { .. }),
            "{channel:?}: open tool loop thinking must stay enabled"
        );
    }

    // 4. Randomness across repeated inbound requests: 40 single-signature requests against a 3-entry
    //    pool must draw more than one distinct signature.
    let mut single_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    single_req.items.push(FlatItem::user_text(0, "turn 1"));
    single_req.items.push(mk_assistant_block(
        1,
        FlatBlock::Thinking {
            text: Some("thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                None,
                "ORIGINAL_INBOUND_SIG",
            )),
            sealed: None,
        },
    ));
    single_req.items.push(FlatItem::assistant_text(1, "reply"));
    single_req.items.push(FlatItem::user_text(2, "turn 2"));
    let shared_single = Arc::new(single_req);
    let mut seen_picks = HashSet::new();
    for _ in 0..40 {
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_single));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut draft, &ctx, &cfg)
            .unwrap();
        let sig = draft
            .items()
            .iter()
            .find_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(s), ..
                } => Some(s.raw_signature.clone()),
                _ => None,
            })
            .expect("replaced signature");
        assert!(pool_sigs.contains(&sig));
        seen_picks.insert(sig);
    }
    assert!(
        seen_picks.len() >= 2,
        "expected randomized selection across 40 requests, saw only {seen_picks:?}"
    );

    // 5. Foreign-vendor (Gemini) signature is still stripped and `redacted_thinking` is never
    //    overwritten with a thinking signature.
    let mut mixed_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    mixed_req.items.push(FlatItem::user_text(0, "q"));
    mixed_req.items.push(mk_assistant_block(
        1,
        FlatBlock::Thinking {
            text: Some("gemini thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some("gem-acct".into()),
                "gemini_thought_sig_abc",
            )),
            sealed: None,
        },
    ));
    mixed_req.items.push(mk_assistant_block(
        1,
        FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::AnthropicRedactedThinking {
                data: "opaque_redacted_blob_xyz".to_owned(),
                origin_account_id: None,
            }),
        },
    ));
    mixed_req.items.push(FlatItem::assistant_text(1, "a"));
    mixed_req.items.push(FlatItem::user_text(2, "next"));
    let mut draft_mixed = AttemptDraft::from_shared(Arc::new(mixed_req));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_mixed, &ctx, &cfg)
        .unwrap();
    assert!(!draft_mixed.items().iter().any(|it| matches!(
        &it.block,
        FlatBlock::Thinking {
            signature: Some(_),
            ..
        }
    )));
    assert!(draft_mixed.items().iter().any(|it| matches!(
        &it.block,
        FlatBlock::Thinking {
            sealed: Some(SealedBlob::AnthropicRedactedThinking { data, .. }),
            ..
        } if data == "opaque_redacted_blob_xyz"
    )));

    // 6. Disabled or empty pool falls back to preserve policy (untouched when preserve=true).
    for inactive_routing in [
        json!({
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": {
                "thinking_signature_pool": {
                    "enabled": false,
                    "signatures": ["EpMCCosBCBAYAipA_POOL_SIG_ALPHA_0001"]
                }
            }
        }),
        json!({
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": {
                "thinking_signature_pool": {
                    "enabled": true,
                    "signatures": []
                }
            }
        }),
    ] {
        let inactive_cfg = AnthropicSanitizerConfig::from_routing_json(&inactive_routing);
        assert!(!inactive_cfg.is_thinking_signature_replace_active());
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_single));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut draft, &ctx, &inactive_cfg)
            .unwrap();
        let sig = draft
            .items()
            .iter()
            .find_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(s), ..
                } => Some(s.raw_signature.clone()),
                _ => None,
            })
            .expect("original signature preserved");
        assert_eq!(sig, "ORIGINAL_INBOUND_SIG");
    }

    // 7. Boundary pool sizes: single-entry pool (3 blocks) and 2-entry pool with 5 blocks (> pool.len())
    //    plus Official Claude Code passthrough channel all replace cleanly without panics.
    let mut five_sig_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    five_sig_req.facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialDirect,
        version: Some("2.1.337".into()),
    };
    for t in 0..5u32 {
        five_sig_req.items.push(FlatItem::user_text(t * 2, "q"));
        five_sig_req.items.push(mk_assistant_block(
            t * 2 + 1,
            FlatBlock::Thinking {
                text: Some(format!("thought {t}")),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    format!("OLD_SIG_{t}"),
                )),
                sealed: None,
            },
        ));
        five_sig_req
            .items
            .push(FlatItem::assistant_text(t * 2 + 1, "a"));
    }
    five_sig_req.items.push(FlatItem::user_text(10, "final"));
    let shared_five = Arc::new(five_sig_req);

    let mut cc_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-cc");
    cc_ctx.official_passthrough = true;

    let cfg_one = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": { "thinking_signature_pool": { "enabled": true, "signatures": ["ONLY_SIG_1"] } }
    }));
    let mut draft_one = AttemptDraft::from_shared(Arc::clone(&shared_five));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_one, &cc_ctx, &cfg_one)
        .unwrap();
    let one_sigs: Vec<String> = draft_one
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(one_sigs, vec!["ONLY_SIG_1"; 5]);

    let two_pool = ["TWO_SIG_A", "TWO_SIG_B"];
    let cfg_two = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": { "thinking_signature_pool": { "enabled": true, "signatures": two_pool } }
    }));
    let mut draft_two = AttemptDraft::from_shared(shared_five);
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_two, &cc_ctx, &cfg_two)
        .unwrap();
    let two_sigs: Vec<String> = draft_two
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(two_sigs.len(), 5);
    assert!(two_sigs.iter().all(|s| two_pool.contains(&s.as_str())));
    assert!(
        two_sigs.windows(2).all(|w| w[0] != w[1]),
        "refill boundary must avoid adjacent repeats with 2-entry pool: {two_sigs:?}"
    );

    // 8. Large pool (2048 entries) exercises both O(1) single-signature and O(K) small-K distinct
    //    fast paths without duplicating within a conversation or collapsing randomness.
    let large_pool: Vec<String> = (0..2048).map(|i| format!("EpMCCos_LARGE_{i:04}")).collect();
    let cfg_large = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": { "thinking_signature_pool": { "enabled": true, "signatures": large_pool } }
    }));
    assert_eq!(cfg_large.thinking_signature_pool.signatures.len(), 2048);
    let mut large_seen = HashSet::new();
    for _ in 0..20 {
        let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_single));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut draft, &ctx, &cfg_large)
            .unwrap();
        let sig = draft
            .items()
            .iter()
            .find_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(s), ..
                } => Some(s.raw_signature.clone()),
                _ => None,
            })
            .expect("replaced sig from large pool");
        assert!(sig.starts_with("EpMCCos_LARGE_"));
        large_seen.insert(sig);
    }
    assert!(
        large_seen.len() >= 10,
        "20 draws from 2048-entry pool should yield wide diversity, got {}",
        large_seen.len()
    );
    let mut draft_large_multi = AttemptDraft::from_shared(Arc::clone(&shared_multi));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_large_multi, &ctx, &cfg_large)
        .unwrap();
    let large_multi_sigs: Vec<String> = draft_large_multi
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(large_multi_sigs.len(), 3);
    assert!(
        large_multi_sigs
            .iter()
            .all(|s| s.starts_with("EpMCCos_LARGE_"))
    );
    assert_eq!(
        large_multi_sigs.iter().collect::<HashSet<_>>().len(),
        3,
        "small-K fast path on 2048-entry pool must draw distinct entries"
    );

    // 9. Explicit non-switch/non-purified forced strip (`ctx.needs_signature_strip = true`)
    //    must suppress pool replacement and strip all historical thinking signatures.
    let mut force_strip_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-force-strip");
    force_strip_ctx.needs_signature_strip = true;
    assert!(!cfg.should_replace_thinking_signatures(&force_strip_ctx));
    let mut draft_force_strip = AttemptDraft::from_shared(Arc::clone(&shared_multi));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_force_strip, &force_strip_ctx, &cfg)
        .unwrap();
    assert!(
        !draft_force_strip.items().iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking {
                signature: Some(_),
                ..
            }
        )),
        "explicit needs_signature_strip on normal turn must strip instead of re-injecting from pool"
    );
    assert!(!draft_force_strip.preserve_thinking_signatures);
}

#[test]
fn thinking_signature_pool_account_ids_allowlist_scopes_replacement_and_preserves_unlisted_slots() {
    let routing_scoped = json!({
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": ["POOL_SCOPED_SIG_1", "POOL_SCOPED_SIG_2"],
                "account_ids": [
                    "  cf-pro-target-1  ",
                    "acct-uuid-target-2",
                    "cf-pro-target-1",
                    "",
                    "bad id with space"
                ]
            }
        },
        "compatibility": {
            "preserve_thinking_signatures": true
        }
    });
    let cfg = AnthropicSanitizerConfig::from_routing_json(&routing_scoped);
    assert!(cfg.is_thinking_signature_replace_active());
    assert_eq!(
        cfg.thinking_signature_pool.account_ids.as_ref(),
        &[
            "cf-pro-target-1".to_owned(),
            "acct-uuid-target-2".to_owned()
        ]
    );

    // Serde round-trip keeps account_ids, and legacy JSON omitting account_ids defaults to [].
    let serialized = serde_json::to_value(&cfg.thinking_signature_pool).unwrap();
    assert_eq!(
        serialized,
        json!({
            "enabled": true,
            "signatures": ["POOL_SCOPED_SIG_1", "POOL_SCOPED_SIG_2"],
            "account_ids": ["cf-pro-target-1", "acct-uuid-target-2"]
        })
    );
    let legacy_pool: AnthropicThinkingSignaturePool = serde_json::from_value(json!({
        "enabled": true,
        "signatures": ["LEGACY_SIG"]
    }))
    .unwrap();
    assert!(legacy_pool.account_ids.is_empty());

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-opus-5-5",
        false,
    ));
    req.items.push(FlatItem::user_text(0, "hello"));
    req.items.push(FlatItem {
        block: FlatBlock::Thinking {
            text: Some("thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                Some("max-prod-uuid".into()),
                "ORIG_SIG_KEEP",
            )),
            sealed: None,
        },
        readonly_protected: true,
        ..FlatItem::assistant_text(1, "")
    });
    req.items.push(FlatItem::user_text(2, "next"));
    let shared = Arc::new(req);

    // 1. Slot matched by `slot_id` (VM ID like `cf-pro-target-1`) has its signature replaced.
    let mut ctx_by_slot = SlotContext::new(TargetChannel::CcNativeCrag, "cf-pro-target-1");
    ctx_by_slot.account_id = "some-other-uuid".into();
    assert!(cfg.should_replace_thinking_signatures(&ctx_by_slot));
    let mut draft_slot = AttemptDraft::from_shared(Arc::clone(&shared));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_slot, &ctx_by_slot, &cfg)
        .unwrap();
    let replaced_slot_sig = draft_slot.items().iter().find_map(|it| match &it.block {
        FlatBlock::Thinking {
            signature: Some(sig),
            ..
        } => Some(sig.raw_signature.as_str()),
        _ => None,
    });
    assert!(matches!(
        replaced_slot_sig,
        Some("POOL_SCOPED_SIG_1" | "POOL_SCOPED_SIG_2")
    ));

    // 2. Slot matched by `account_id` (Anthropic account_uuid) also has its signature replaced.
    let mut ctx_by_acct = SlotContext::new(TargetChannel::CcNativeCrag, "cf-unlisted-slot");
    ctx_by_acct.account_id = "acct-uuid-target-2".into();
    assert!(cfg.should_replace_thinking_signatures(&ctx_by_acct));
    let mut draft_acct = AttemptDraft::from_shared(Arc::clone(&shared));
    let direct_count = AnthropicPreSanitizer::replace_thinking_signatures_in_draft(
        &mut draft_acct,
        &ctx_by_acct,
        &cfg.thinking_signature_pool,
    );
    assert_eq!(direct_count, 1);

    // 3. Unlisted production Max account is completely untouched (both sanitize & direct helper).
    let mut ctx_other = SlotContext::new(TargetChannel::CcNativeCrag, "cf-max-prod-999");
    ctx_other.account_id = "max-prod-uuid".into();
    assert!(!cfg.should_replace_thinking_signatures(&ctx_other));
    let mut draft_other = AttemptDraft::from_shared(Arc::clone(&shared));
    assert_eq!(
        AnthropicPreSanitizer::replace_thinking_signatures_in_draft(
            &mut draft_other,
            &ctx_other,
            &cfg.thinking_signature_pool,
        ),
        0
    );
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_other, &ctx_other, &cfg)
        .unwrap();
    let untouched_sig = draft_other.items().iter().find_map(|it| match &it.block {
        FlatBlock::Thinking {
            signature: Some(sig),
            ..
        } => Some(sig.raw_signature.as_str()),
        _ => None,
    });
    assert_eq!(untouched_sig, Some("ORIG_SIG_KEEP"));
}

#[test]
fn thinking_signature_resume_conversation_multi_scheme_and_mixed_formats() {
    // Representative signatures across the four protobuf/base64 schema families observed on
    // real Claude 4.5 / 4.6 / 4.7 / 5 / Fable upstreams (synthetic payloads, same prefixes):
    //   V0 (Opus 4.5), V1-16 (Sonnet 4.6 / Haiku 4.5), V1-15 (Opus 4.6 / 4.7 omitted), V2 (Opus 5 / Fable 5).
    const SIG_V0: &str = "EvUBGgyfeWS8IC1GGvx8_RESUME_V0_OLD_ACCT";
    const SIG_V16: &str = "EoYICosBCBAYAipAGdGDrAKd_RESUME_V16_OLD_ACCT";
    const SIG_V15_EMPTY: &str = "ErgECokBCA8YAipAw4jPTDPi_RESUME_V15_OMITTED";
    const SIG_V2_NONE: &str = "CAISrQQKhwEIEBgCKkB8QG4N_RESUME_V2_CURRENT_ACCT";

    let pool_sigs = vec![
        "EpgCCosBCBAYAipA_COMPACT_POOL_V16_A".to_owned(),
        "ErgECokBCA8YAipA_COMPACT_POOL_V15_B".to_owned(),
        "CAISoAQKiAEIEBgC_COMPACT_POOL_V2_C".to_owned(),
        "EvUBGgyfeWS8IC1G_COMPACT_POOL_V0_D".to_owned(),
    ];

    let mk_assistant_block = |turn: u32, block: FlatBlock| FlatItem {
        block,
        readonly_protected: true,
        ..FlatItem::assistant_text(turn, "")
    };

    // Simulated resumed 4-turn conversation mixing prior-account, unknown-owner, omitted-text,
    // and current-account thinking blocks across all four signature families.
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-opus-4-7",
        false,
    ));
    req.params.thinking = ThinkingMode::Adaptive { display: None };
    req.items = vec![
        FlatItem::user_text(0, "turn 1"),
        mk_assistant_block(
            1,
            FlatBlock::Thinking {
                text: Some("opus 4.5 thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some("acct-old".into()),
                    SIG_V0,
                )),
                sealed: None,
            },
        ),
        FlatItem::assistant_text(1, "reply 1"),
        FlatItem::user_text(2, "turn 2"),
        mk_assistant_block(
            3,
            FlatBlock::Thinking {
                text: Some("sonnet 4.6 thought".to_owned()),
                signature: Some(VendorSignature::new(VendorProto::Anthropic, None, SIG_V16)),
                sealed: None,
            },
        ),
        FlatItem::assistant_text(3, "reply 2"),
        FlatItem::user_text(4, "turn 3"),
        mk_assistant_block(
            5,
            FlatBlock::Thinking {
                text: Some(String::new()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    SIG_V15_EMPTY,
                )),
                sealed: None,
            },
        ),
        FlatItem::assistant_text(5, "reply 3"),
        FlatItem::user_text(6, "turn 4"),
        mk_assistant_block(
            7,
            FlatBlock::Thinking {
                text: None,
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some("acct-cur".into()),
                    SIG_V2_NONE,
                )),
                sealed: None,
            },
        ),
        FlatItem::assistant_text(7, "reply 4"),
        FlatItem::user_text(8, "resume turn 5"),
    ];
    req.after_parse();
    let shared = Arc::new(req);

    let extract_sigs = |draft: &AttemptDraft| -> Vec<(Option<String>, String)> {
        draft
            .items()
            .iter()
            .filter_map(|it| match &it.block {
                FlatBlock::Thinking {
                    text,
                    signature: Some(s),
                    ..
                } => Some((text.clone(), s.raw_signature.clone())),
                _ => None,
            })
            .collect()
    };

    for channel in [
        TargetChannel::CcNativeCrag,
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
    ] {
        let mut ctx_normal = SlotContext::new(channel, "slot-cur");
        ctx_normal.account_id = "acct-cur".into();

        // Scheme 1: Preserve all (`inbound = true, pool = off`).
        let cfg_preserve = AnthropicSanitizerConfig::from_routing_json(&json!({
            "compatibility": { "preserve_thinking_signatures": true }
        }));
        let mut d_preserve = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut d_preserve, &ctx_normal, &cfg_preserve)
            .unwrap();
        let kept_sigs: Vec<String> = extract_sigs(&d_preserve)
            .into_iter()
            .map(|(_, s)| s)
            .collect();
        // Scheme 1: Preserve (`inbound = true, pool = off`) retains same-account and unknown-owner
        // format families while rejecting blocks explicitly owned by a foreign account (`acct-old`).
        assert_eq!(
            kept_sigs,
            vec![SIG_V16, SIG_V15_EMPTY, SIG_V2_NONE],
            "{channel:?}: preserve scheme must retain non-foreign format families and reject foreign acct-old"
        );
        assert!(matches!(
            d_preserve.params().thinking,
            ThinkingMode::Adaptive { .. }
        ));

        // Scheme 2: Strip all (`inbound = false, pool = off`).
        let cfg_strip = AnthropicSanitizerConfig::from_routing_json(&json!({
            "compatibility": { "preserve_thinking_signatures": false }
        }));
        let mut d_strip = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut d_strip, &ctx_normal, &cfg_strip)
            .unwrap();
        assert!(
            extract_sigs(&d_strip).is_empty(),
            "{channel:?}: strip scheme must remove all resumed historical thinking blocks"
        );
        // Non-tool text conversation keeps adaptive thinking enabled for the new turn!
        assert!(matches!(
            d_strip.params().thinking,
            ThinkingMode::Adaptive { .. }
        ));

        // Scheme 3: Post-switch purified follow-up (`slot_switched = false, session_purified = true`,
        //           `inbound = true, on_switch = false, pool = off`) -> `PreserveTargetAccountOnly`.
        let mut ctx_purified = ctx_normal.clone();
        ctx_purified.session_purified = true;
        ctx_purified.needs_signature_strip = true;
        let mut d_purified = AttemptDraft::from_shared(Arc::clone(&shared));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut d_purified, &ctx_purified, &cfg_preserve)
            .unwrap();
        let purified_sigs: Vec<String> = extract_sigs(&d_purified)
            .into_iter()
            .map(|(_, s)| s)
            .collect();
        assert_eq!(
            purified_sigs,
            vec![SIG_V2_NONE],
            "{channel:?}: post-switch purified turn must strip resumed foreign/unknown turns and keep only target-account signature"
        );

        // Scheme 4: Active thinking signature pool (`pool = on`), tested across normal, switched,
        //           and purified turns even with `preserve = false, on_switch = false`.
        let cfg_pool = AnthropicSanitizerConfig::from_routing_json(&json!({
            "compatibility": {
                "preserve_thinking_signatures": false,
                "preserve_thinking_signatures_on_switch": false
            },
            "anthropic": {
                "thinking_signature_pool": {
                    "enabled": true,
                    "signatures": pool_sigs
                }
            }
        }));
        let mut ctx_switch = ctx_normal.clone();
        ctx_switch.slot_switched = true;
        ctx_switch.session_purified = true;
        ctx_switch.needs_signature_strip = true;
        for (label, ctx_case) in [
            ("normal", &ctx_normal),
            ("switch", &ctx_switch),
            ("purified", &ctx_purified),
        ] {
            let mut d_pool = AttemptDraft::from_shared(Arc::clone(&shared));
            AnthropicPreSanitizer
                .sanitize_with_config(&mut d_pool, ctx_case, &cfg_pool)
                .unwrap();
            let replaced = extract_sigs(&d_pool);
            assert_eq!(
                replaced.len(),
                4,
                "{channel:?}/{label}: all 4 thinking blocks (incl. empty & None text) must be replaced"
            );
            assert_eq!(replaced[2].0.as_deref(), Some(""));
            assert_eq!(replaced[3].0, None);
            let unique: HashSet<&String> = replaced.iter().map(|(_, s)| s).collect();
            assert_eq!(
                unique.len(),
                4,
                "{channel:?}/{label}: 4 signatures with 4-entry pool should draw 4 distinct entries"
            );
            for (_, sig) in &replaced {
                assert!(pool_sigs.contains(sig), "{channel:?}/{label}: {sig}");
            }
            assert!(d_pool.preserve_thinking_signatures);
            assert!(matches!(
                d_pool.params().thinking,
                ThinkingMode::Adaptive { .. }
            ));
        }
    }
}

#[test]
fn thinking_signature_open_tool_loop_mixed_redacted_and_multistep_pool_behavior() {
    let pool_sigs = vec![
        "EpgCCosBCBAYAipA_TOOL_POOL_1".to_owned(),
        "ErgECokBCA8YAipA_TOOL_POOL_2".to_owned(),
        "CAISoAQKiAEIEBgC_TOOL_POOL_3".to_owned(),
    ];
    let cfg_pool = AnthropicSanitizerConfig::from_routing_json(&json!({
        "compatibility": {
            "preserve_thinking_signatures": false,
            "preserve_thinking_signatures_on_switch": false
        },
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": pool_sigs
            }
        }
    }));
    let cfg_strip = AnthropicSanitizerConfig::from_routing_json(&json!({
        "compatibility": {
            "preserve_thinking_signatures": false,
            "preserve_thinking_signatures_on_switch": false
        }
    }));

    let mk_asst = |turn: u32, block: FlatBlock| FlatItem {
        block,
        readonly_protected: true,
        ..FlatItem::assistant_text(turn, "")
    };
    let mk_user = |turn: u32, block: FlatBlock| FlatItem {
        block,
        ..FlatItem::user_text(turn, "")
    };

    let mut ctx_switch = SlotContext::new(TargetChannel::CcNativeCrag, "slot-b");
    ctx_switch.account_id = "acct-b".into();
    ctx_switch.slot_switched = true;
    ctx_switch.session_purified = true;
    ctx_switch.needs_signature_strip = true;

    // 1. Open tool loop carrying BOTH foreign `redacted_thinking` AND a signed `thinking` block:
    //    - With `pool = on`, stripping the foreign `redacted_thinking` must NOT nuke the
    //      co-located pool-replaceable `thinking` block or downgrade `ThinkingMode`.
    //    - With `pool = off`, both are stripped and `ThinkingMode` safely downgrades to `Disabled`.
    let mut mixed_loop = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    mixed_loop.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(1024),
        display: None,
    };
    mixed_loop.items = vec![
        FlatItem::user_text(0, "inspect file"),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "OLD_SLOT_REDACTED_BLOB".to_owned(),
                    origin_account_id: Some("acct-a".into()),
                }),
            },
        ),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: Some("plan before read".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some("acct-a".into()),
                    "OLD_SLOT_THINKING_SIG",
                )),
                sealed: None,
            },
        ),
        mk_asst(
            1,
            FlatBlock::ToolCall {
                call_id: "toolu_01MixedLoop000000000001".to_owned(),
                name: "Read".to_owned(),
                args_json: r#"{"path":"a.rs"}"#.to_owned(),
                signature: None,
            },
        ),
        mk_user(
            2,
            FlatBlock::ToolResult {
                call_id: "toolu_01MixedLoop000000000001".to_owned(),
                output_text: "ok".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
                tool_name: Some("Read".to_owned()),
            },
        ),
    ];
    mixed_loop.after_parse();
    let shared_mixed = Arc::new(mixed_loop);

    let mut d_mixed_pool = AttemptDraft::from_shared(Arc::clone(&shared_mixed));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_mixed_pool, &ctx_switch, &cfg_pool)
        .unwrap();
    assert!(
        matches!(d_mixed_pool.params().thinking, ThinkingMode::Enabled { .. }),
        "pool-active open tool loop with co-located signed thinking must keep thinking enabled"
    );
    assert!(
        !d_mixed_pool.items().iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::AnthropicRedactedThinking { .. }),
                ..
            }
        )),
        "incompatible redacted_thinking must still be stripped on switch"
    );
    let mixed_pool_sigs: Vec<String> = d_mixed_pool
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(mixed_pool_sigs.len(), 1);
    assert!(pool_sigs.contains(&mixed_pool_sigs[0]));

    let mut d_mixed_strip = AttemptDraft::from_shared(shared_mixed);
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_mixed_strip, &ctx_switch, &cfg_strip)
        .unwrap();
    assert_eq!(d_mixed_strip.params().thinking, ThinkingMode::Disabled);
    assert!(
        !d_mixed_strip
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. }))
    );

    // 2. Open tool loop carrying ONLY `redacted_thinking` (no signed `thinking` block):
    //    even with `pool = on`, pool never fabricates thinking blocks, so stripping the sole
    //    `redacted_thinking` MUST still downgrade `params.thinking = ThinkingMode::Disabled`.
    let mut redacted_only = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    redacted_only.params.thinking = ThinkingMode::Adaptive { display: None };
    redacted_only.items = vec![
        FlatItem::user_text(0, "inspect file"),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "SOLE_REDACTED_BLOB".to_owned(),
                    origin_account_id: None,
                }),
            },
        ),
        mk_asst(
            1,
            FlatBlock::ToolCall {
                call_id: "toolu_01SoleRedacted000000001".to_owned(),
                name: "Read".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
        ),
        mk_user(
            2,
            FlatBlock::ToolResult {
                call_id: "toolu_01SoleRedacted000000001".to_owned(),
                output_text: "ok".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
                tool_name: Some("Read".to_owned()),
            },
        ),
    ];
    redacted_only.after_parse();
    let mut d_redacted_only = AttemptDraft::from_shared(Arc::new(redacted_only));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_redacted_only, &ctx_switch, &cfg_pool)
        .unwrap();
    assert_eq!(
        d_redacted_only.params().thinking,
        ThinkingMode::Disabled,
        "sole redacted_thinking stripped in open tool loop must still downgrade thinking"
    );
    assert!(
        !d_redacted_only
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. }))
    );

    // 3. Multi-step 2-round open tool loop:
    //    - Case 3a: both rounds carry signed thinking -> pool replaces both with distinct entries
    //      and keeps `ThinkingMode::Enabled` active across switch.
    //    - Case 3b: round 1 has only stripped `redacted_thinking` while round 2 has signed thinking
    //      -> round 1 has zero surviving crypto blocks, so open loop safely downgrades to Disabled.
    let mut two_step = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    two_step.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(1024),
        display: None,
    };
    two_step.items = vec![
        FlatItem::user_text(0, "call alpha then beta"),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: Some("step 1 unsigned stray".to_owned()),
                signature: None,
                sealed: None,
            },
        ),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: Some("step 1 signed".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "FOREIGN_STEP1_SIG",
                )),
                sealed: None,
            },
        ),
        mk_asst(
            1,
            FlatBlock::ToolCall {
                call_id: "toolu_01StepOne00000000000001".to_owned(),
                name: "Read".to_owned(),
                args_json: r#"{"k":"alpha"}"#.to_owned(),
                signature: None,
            },
        ),
        mk_user(
            2,
            FlatBlock::ToolResult {
                call_id: "toolu_01StepOne00000000000001".to_owned(),
                output_text: "120".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
                tool_name: Some("Read".to_owned()),
            },
        ),
        mk_asst(
            3,
            FlatBlock::Thinking {
                text: Some(String::new()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "FOREIGN_STEP2_SIG",
                )),
                sealed: None,
            },
        ),
        mk_asst(
            3,
            FlatBlock::ToolCall {
                call_id: "toolu_01StepTwo00000000000002".to_owned(),
                name: "Read".to_owned(),
                args_json: r#"{"k":"beta"}"#.to_owned(),
                signature: None,
            },
        ),
        mk_user(
            4,
            FlatBlock::ToolResult {
                call_id: "toolu_01StepTwo00000000000002".to_owned(),
                output_text: "340".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
                tool_name: Some("Read".to_owned()),
            },
        ),
    ];
    two_step.after_parse();

    let mut d_two_step = AttemptDraft::from_shared(Arc::new(two_step.clone()));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_two_step, &ctx_switch, &cfg_pool)
        .unwrap();
    assert!(matches!(
        d_two_step.params().thinking,
        ThinkingMode::Enabled { .. }
    ));
    let two_step_sigs: Vec<String> = d_two_step
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        two_step_sigs.len(),
        2,
        "stray unsigned thinking dropped; both signed steps replaced"
    );
    assert_ne!(two_step_sigs[0], two_step_sigs[1]);
    assert!(two_step_sigs.iter().all(|s| pool_sigs.contains(s)));

    // Case 3b: replace step 1's signed block with a stripped-only redacted_thinking block.
    let mut broken_step1 = two_step;
    broken_step1.items[1].block = FlatBlock::Thinking {
        text: None,
        signature: None,
        sealed: Some(SealedBlob::AnthropicRedactedThinking {
            data: "OLD_STEP1_REDACTED".to_owned(),
            origin_account_id: None,
        }),
    };
    broken_step1.items.remove(2);
    broken_step1.after_parse();
    let mut d_broken_step1 = AttemptDraft::from_shared(Arc::new(broken_step1));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_broken_step1, &ctx_switch, &cfg_pool)
        .unwrap();
    assert_eq!(
        d_broken_step1.params().thinking,
        ThinkingMode::Disabled,
        "open tool loop must downgrade when any assistant turn inside the loop loses all thinking blocks"
    );
    assert!(
        !d_broken_step1
            .items()
            .iter()
            .any(|it| matches!(it.block, FlatBlock::Thinking { .. }))
    );

    // 4. Surviving valid `redacted_thinking` co-located with a stray unsigned `thinking` block
    //    on a normal (non-switch) default-preserve turn must NOT falsely break the open tool loop
    //    whether `pool` is ON or OFF.
    let cfg_preserve_pool = AnthropicSanitizerConfig::from_routing_json(&json!({
        "compatibility": { "preserve_thinking_signatures": true },
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": pool_sigs
            }
        }
    }));
    let cfg_preserve_only = AnthropicSanitizerConfig::from_routing_json(&json!({
        "compatibility": { "preserve_thinking_signatures": true }
    }));
    let mut ctx_normal = SlotContext::new(TargetChannel::CcNativeCrag, "slot-b");
    ctx_normal.account_id = "acct-b".into();

    let mut redacted_plus_stray = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-opus-4-7",
        false,
    ));
    redacted_plus_stray.params.thinking = ThinkingMode::Adaptive { display: None };
    redacted_plus_stray.items = vec![
        FlatItem::user_text(0, "inspect file"),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "VALID_REDACTED_BLOB".to_owned(),
                    origin_account_id: Some("acct-b".into()),
                }),
            },
        ),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: Some("stray unsigned".to_owned()),
                signature: None,
                sealed: None,
            },
        ),
        mk_asst(
            1,
            FlatBlock::ToolCall {
                call_id: "toolu_01RedactedStray0000001".to_owned(),
                name: "Read".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
        ),
        mk_user(
            2,
            FlatBlock::ToolResult {
                call_id: "toolu_01RedactedStray0000001".to_owned(),
                output_text: "ok".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
                tool_name: Some("Read".to_owned()),
            },
        ),
    ];
    redacted_plus_stray.after_parse();
    let shared_redacted_stray = Arc::new(redacted_plus_stray);
    for (label, cfg_case) in [
        ("preserve+pool", &cfg_preserve_pool),
        ("preserve-only", &cfg_preserve_only),
    ] {
        let mut d_red = AttemptDraft::from_shared(Arc::clone(&shared_redacted_stray));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut d_red, &ctx_normal, cfg_case)
            .unwrap();
        assert!(
            matches!(d_red.params().thinking, ThinkingMode::Adaptive { .. }),
            "{label}: surviving valid redacted_thinking must keep open tool loop thinking enabled"
        );
        assert!(
            d_red.items().iter().any(|it| matches!(
                &it.block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::AnthropicRedactedThinking { data, .. }),
                    ..
                } if data == "VALID_REDACTED_BLOB"
            )),
            "{label}: valid redacted_thinking must survive when stray unsigned block is dropped"
        );
        assert!(
            !d_red.items().iter().any(|it| matches!(
                &it.block,
                FlatBlock::Thinking {
                    signature: None,
                    sealed: None,
                    ..
                }
            )),
            "{label}: stray unsigned thinking block must be dropped"
        );
    }

    // 5. Non-thinking `SealedBlob::Opaque` (e.g. compaction) MUST NOT satisfy the surviving
    //    thinking-block check when the turn's only real `redacted_thinking` is stripped.
    let mut opaque_and_stripped_redacted = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    opaque_and_stripped_redacted.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(1024),
        display: None,
    };
    opaque_and_stripped_redacted.items = vec![
        FlatItem::user_text(0, "compact and run tool"),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({"type": "compaction", "content": "summary"}),
                }),
            },
        ),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "STRIPPED_REDACTED".to_owned(),
                    origin_account_id: Some("acct-a".into()),
                }),
            },
        ),
        mk_asst(
            1,
            FlatBlock::ToolCall {
                call_id: "toolu_01OpaqueOnly000000001".to_owned(),
                name: "Read".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
        ),
        mk_user(
            2,
            FlatBlock::ToolResult {
                call_id: "toolu_01OpaqueOnly000000001".to_owned(),
                output_text: "ok".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
                tool_name: Some("Read".to_owned()),
            },
        ),
    ];
    opaque_and_stripped_redacted.after_parse();
    let mut d_opaque = AttemptDraft::from_shared(Arc::new(opaque_and_stripped_redacted));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_opaque, &ctx_switch, &cfg_pool)
        .unwrap();
    assert_eq!(
        d_opaque.params().thinking,
        ThinkingMode::Disabled,
        "non-thinking Opaque block must not prevent open-loop thinking downgrade"
    );
    assert!(
        d_opaque.items().iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    ..
                }),
                ..
            }
        )),
        "Anthropic Opaque compaction block must still be preserved"
    );

    // 6. API-Direct default-preserve + pool + foreign Gemini sig co-located with Anthropic sig
    //    in an open tool loop keeps thinking enabled, strips foreign sig, and replaces Anthropic sig.
    let mut ctx_direct = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "ep-direct",
    );
    ctx_direct.account_id = "ep-direct".into();
    let mut direct_mixed = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    direct_mixed.params.thinking = ThinkingMode::Enabled {
        budget_tokens: Some(1024),
        display: None,
    };
    direct_mixed.items = vec![
        FlatItem::user_text(0, "run tool"),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: Some("foreign gemini thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    "gem_foreign_sig",
                )),
                sealed: None,
            },
        ),
        mk_asst(
            1,
            FlatBlock::Thinking {
                text: Some("anthropic thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "OLD_ANTHROPIC_SIG",
                )),
                sealed: None,
            },
        ),
        mk_asst(
            1,
            FlatBlock::ToolCall {
                call_id: "toolu_01DirectMixed00000001".to_owned(),
                name: "Read".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
        ),
        mk_user(
            2,
            FlatBlock::ToolResult {
                call_id: "toolu_01DirectMixed00000001".to_owned(),
                output_text: "ok".to_owned(),
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
                is_error: false,
                tool_name: Some("Read".to_owned()),
            },
        ),
    ];
    direct_mixed.after_parse();
    let mut d_direct = AttemptDraft::from_shared(Arc::new(direct_mixed));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_direct, &ctx_direct, &cfg_preserve_pool)
        .unwrap();
    assert!(matches!(
        d_direct.params().thinking,
        ThinkingMode::Enabled { .. }
    ));
    let direct_sigs: Vec<String> = d_direct
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(direct_sigs.len(), 1);
    assert!(pool_sigs.contains(&direct_sigs[0]));
}

#[test]
fn thinking_signature_pool_slot_override_supports_zero_inject_pool_on_off_and_inherit() {
    let pool_sigs = vec!["ZERO_POOL_SIG_A".to_owned(), "ZERO_POOL_SIG_B".to_owned()];

    // Global disabled, but signature library populated:
    // - override = Some(true) -> active (replaces thinking signatures)
    // - override = None       -> inactive
    // - override = Some(false)-> inactive
    let cfg_global_off = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": false,
                "signatures": pool_sigs,
                "account_ids": ["other-slot"]
            }
        }
    }));
    let mut ctx_on = SlotContext::new(TargetChannel::CcNativeCrag, "slot-zero");
    ctx_on.account_id = CompactString::const_new("acct-zero");
    ctx_on.thinking_signature_replace_override = Some(true);
    assert!(cfg_global_off.should_replace_thinking_signatures(&ctx_on));

    let mut ctx_inherit = ctx_on.clone();
    ctx_inherit.thinking_signature_replace_override = None;
    assert!(!cfg_global_off.should_replace_thinking_signatures(&ctx_inherit));

    let mut ctx_off = ctx_on.clone();
    ctx_off.thinking_signature_replace_override = Some(false);
    assert!(!cfg_global_off.should_replace_thinking_signatures(&ctx_off));

    // Empty fingerprint library must stay inactive even when pool override is Some(true).
    let cfg_empty = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "thinking_signature_pool": { "enabled": false, "signatures": [] }
        }
    }));
    assert!(!cfg_empty.should_replace_thinking_signatures(&ctx_on));

    // Forced-strip retry still takes precedence over pool override = Some(true).
    let mut ctx_forced_strip = ctx_on.clone();
    ctx_forced_strip.needs_signature_strip = true;
    assert!(!cfg_global_off.should_replace_thinking_signatures(&ctx_forced_strip));

    // Global enabled for all accounts:
    // - override = Some(false) -> force disabled for this zero-inject pool!
    // - override = None        -> inherits global enabled = true
    let cfg_global_on = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": pool_sigs,
                "account_ids": []
            }
        }
    }));
    assert!(!cfg_global_on.should_replace_thinking_signatures(&ctx_off));
    assert!(cfg_global_on.should_replace_thinking_signatures(&ctx_inherit));

    // End-to-end sanitizer check under the default `preserve_thinking_signatures = false` policy:
    // - override=Some(true) replaces inbound signature (even foreign-owned) and rebinds
    //   `origin_account_id` to the target account while stripping unreplaceable `redacted_thinking`
    //   and arming `draft.preserve_thinking_signatures = true` for `signature_repair`.
    assert!(!cfg_global_off.preserve_thinking_signatures);
    let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-opus-5-5",
        false,
    ));
    flat.items = vec![
        FlatItem::user_text(0, "turn 1"),
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("reasoning".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    Some(CompactString::const_new("acct-foreign")),
                    "ORIGINAL_ZERO_SIG",
                )),
                sealed: None,
            },
            ..FlatItem::user_text(1, "")
        },
        FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "foreign_redacted_blob".to_owned(),
                    origin_account_id: Some(CompactString::const_new("acct-foreign")),
                }),
            },
            ..FlatItem::user_text(1, "")
        },
        FlatItem::user_text(2, "turn 2"),
    ];
    flat.after_parse();
    let mut draft_on = AttemptDraft::from_shared(Arc::new(flat.clone()));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_on, &ctx_on, &cfg_global_off)
        .unwrap();
    let (replaced_sig, rebound_owner) = match &draft_on.items()[1].block {
        FlatBlock::Thinking {
            signature: Some(s), ..
        } => (s.raw_signature.as_str(), s.origin_account_id.as_deref()),
        other => panic!("expected replaced thinking block, got {other:?}"),
    };
    assert!(
        pool_sigs.iter().any(|s| s == replaced_sig),
        "zero-inject pool override=On must replace from global signature library, got {replaced_sig}"
    );
    assert_ne!(replaced_sig, "ORIGINAL_ZERO_SIG");
    assert_eq!(
        rebound_owner,
        Some("acct-zero"),
        "replaced signature must rebind origin_account_id to target account so api_direct foreign-owner guard accepts it"
    );
    assert!(
        !draft_on.items().iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::AnthropicRedactedThinking { .. }),
                ..
            }
        )),
        "default StripAll must still strip foreign redacted_thinking under override=On"
    );
    assert!(
        draft_on.preserve_thinking_signatures,
        "override=On with replaced thinking signatures must keep signature_repair armed"
    );

    // End-to-end sanitizer check under default `preserve_thinking_signatures = false`:
    // override=Some(false) suppresses global pool and strips inbound thinking signatures cleanly.
    assert!(!cfg_global_on.preserve_thinking_signatures);
    let mut draft_off_default = AttemptDraft::from_shared(Arc::new(flat.clone()));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_off_default, &ctx_off, &cfg_global_on)
        .unwrap();
    assert!(
        !draft_off_default.items().iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking {
                signature: Some(_),
                ..
            }
        )),
        "override=Off under default preserve=false must strip inbound thinking signatures"
    );
    assert!(!draft_off_default.preserve_thinking_signatures);

    // End-to-end sanitizer check with explicit `preserve_thinking_signatures = true`:
    // override=Some(false) keeps unknown-owner/same-account signature even when global enabled=true.
    let mut flat_unknown_owner = flat;
    flat_unknown_owner.items[1].block = FlatBlock::Thinking {
        text: Some("reasoning".to_owned()),
        signature: Some(VendorSignature::new(
            VendorProto::Anthropic,
            None,
            "ORIGINAL_ZERO_SIG",
        )),
        sealed: None,
    };
    let mut cfg_preserve = cfg_global_on.clone();
    cfg_preserve.preserve_thinking_signatures = true;
    let mut draft_off = AttemptDraft::from_shared(Arc::new(flat_unknown_owner));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_off, &ctx_off, &cfg_preserve)
        .unwrap();
    let preserved_sig = match &draft_off.items()[1].block {
        FlatBlock::Thinking {
            signature: Some(s), ..
        } => s.raw_signature.as_str(),
        other => panic!("expected preserved thinking block, got {other:?}"),
    };
    assert_eq!(preserved_sig, "ORIGINAL_ZERO_SIG");
}

#[test]
fn third_party_coding_agent_system_headers_are_scrubbed_and_flagged_without_breaking_zero_inject_sigs()
 {
    let cases = [
        (
            "You are CodeBuddy Code.\n<codebuddy_background_info>\nInstalled from @tencent-ai/codebuddy-code (https://cnb.cool/codebuddy/codebuddy-code).\n</codebuddy_background_info>",
            "codebuddy",
            &[
                "CodeBuddy",
                "codebuddy_background_info",
                "@tencent-ai/codebuddy-code",
                "Claude Code Code",
            ][..],
        ),
        (
            "<runtime_info>\nIn case you're asked: you are running in T3 Code through the Claude Code harness.\n</runtime_info>\n## T3 Code orchestration\nKeep commits clean.",
            "t3_code",
            &["T3 Code", "runtime_info"][..],
        ),
    ];

    let pool_sigs = vec![
        "EpMCCosBCBAYAipA_POOL_SIG_ZERO_0001".to_owned(),
        "EpMCCosBCBAYAipA_POOL_SIG_ZERO_0002".to_owned(),
    ];
    let cfg = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "brand_sanitizer": { "enabled": true },
            "third_party_system_prompt_scrub": true,
            "thinking_signature_pool": {
                "enabled": false,
                "signatures": pool_sigs,
            }
        }
    }));

    for (prompt, expected_agent, forbidden) in cases {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        req.facts.client_origin = ClientOrigin::ThirdParty;
        req.directives.push(SystemDirective::custom_leading(prompt));
        req.items = vec![
            FlatItem::user_text(0, "turn 1"),
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("thought".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        Some(CompactString::const_new("acct-prev")),
                        "INBOUND_ZERO_SIG",
                    )),
                    sealed: None,
                },
                ..FlatItem::user_text(1, "")
            },
            FlatItem::user_text(2, "turn 2"),
        ];
        req.after_parse();

        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-zero");
        ctx.account_id = CompactString::const_new("acct-zero");
        ctx.persona_preset = Some(CompactString::const_new("zero"));
        ctx.thinking_signature_replace_override = Some(true);

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        AnthropicPreSanitizer
            .sanitize_with_config(&mut draft, &ctx, &cfg)
            .unwrap();

        let sys = &draft.directives()[0].text;
        for needle in forbidden {
            assert!(
                !sys.contains(needle),
                "third-party header `{needle}` must be scrubbed for {expected_agent}: {sys}"
            );
        }
        assert_eq!(
            draft
                .passthrough()
                .extra_fields
                .get("third_party_agent_system_scrubbed"),
            Some(&Value::Bool(true)),
            "must flag third_party_agent_system_scrubbed for {expected_agent}"
        );
        assert_eq!(
            draft
                .passthrough()
                .extra_fields
                .get("third_party_agent_detected")
                .and_then(Value::as_str),
            Some(expected_agent)
        );
        // PR #5300 zero-inject thinking signature replacement must remain 100% active.
        let replaced_sig = match &draft.items()[1].block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => s.raw_signature.as_str(),
            other => panic!("expected replaced thinking sig for {expected_agent}, got {other:?}"),
        };
        assert!(
            pool_sigs.iter().any(|s| s == replaced_sig),
            "PR #5300 zero_inject thinking-signature replacement must still fire: {replaced_sig}"
        );
    }

    // Opt-in `third_party_system_prompt_scrub: true` scrubs explicit third-party headers even
    // when general `brand_sanitizer.enabled` is false, while leaving clean custom prompts untouched.
    let cfg_opt_in = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "brand_sanitizer": { "enabled": false },
            "third_party_system_prompt_scrub": true
        }
    }));
    assert!(!cfg_opt_in.enabled);
    assert!(cfg_opt_in.scrub_third_party_agent_headers);

    let mut clean_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    clean_req.directives.push(SystemDirective::custom_leading(
        "You are a helpful SQL assistant.",
    ));
    clean_req.items.push(FlatItem::user_text(0, "SELECT 1"));
    clean_req.after_parse();
    let mut clean_draft = AttemptDraft::from_shared(Arc::new(clean_req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-clean");
    AnthropicPreSanitizer
        .sanitize_with_config(&mut clean_draft, &ctx, &cfg_opt_in)
        .unwrap();
    assert_eq!(
        clean_draft.directives()[0].text,
        "You are a helpful SQL assistant."
    );
    assert!(
        !clean_draft
            .passthrough()
            .extra_fields
            .contains_key("third_party_agent_system_scrubbed")
    );

    // 4. Multi-block `system[]` under opt-in `third_party_system_prompt_scrub` scrubs sibling
    //    domestic blocks too, and uppercase `<RUNTIME_INFO>` with curly apostrophe in `messages[0]`
    //    is detected & stripped while leaving the user's real request intact.
    let mut multi_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    multi_req.directives.push(SystemDirective::custom_leading(
        "You are CodeBuddy, an engineering assistant.",
    ));
    multi_req.directives.push(SystemDirective::custom_leading(
        "Follow CodeBuddy tool usage conventions carefully.",
    ));
    multi_req.items.push(FlatItem::user_text(0, "Fix tests"));
    multi_req.after_parse();
    let mut multi_draft = AttemptDraft::from_shared(Arc::new(multi_req));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut multi_draft, &ctx, &cfg_opt_in)
        .unwrap();
    assert!(!multi_draft.directives()[0].text.contains("CodeBuddy"));
    assert!(
        !multi_draft.directives()[1].text.contains("CodeBuddy"),
        "sibling system block must be scrubbed once third-party agent detected: {}",
        multi_draft.directives()[1].text
    );
    assert_eq!(
        multi_draft
            .passthrough()
            .extra_fields
            .get("third_party_agent_system_scrubbed"),
        Some(&json!(true))
    );

    let mut t3_msg0 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    t3_msg0.items.push(FlatItem::user_text(
        0,
        "<RUNTIME_INFO>In case you’re asked: you are running in T3 Code through the Claude Code harness.</RUNTIME_INFO>\nInspect main.rs",
    ));
    t3_msg0.after_parse();
    let mut t3_draft = AttemptDraft::from_shared(Arc::new(t3_msg0));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut t3_draft, &ctx, &cfg_opt_in)
        .unwrap();
    let FlatBlock::Text { text: t3_text, .. } = &t3_draft.items()[0].block else {
        panic!("expected text block");
    };
    assert!(
        !t3_text.contains("T3 Code") && !t3_text.contains("RUNTIME_INFO"),
        "uppercase <RUNTIME_INFO> with curly apostrophe must be stripped: {t3_text}"
    );
    assert!(t3_text.contains("Inspect main.rs"));
    assert_eq!(
        t3_draft
            .passthrough()
            .extra_fields
            .get("third_party_agent_system_scrubbed"),
        Some(&json!(true))
    );
}

#[test]
fn server_tool_use_id_sanitization_rewrites_invalid_ids_and_rejects_empty_locally() {
    assert!(is_valid_anthropic_server_tool_use_id("srvtoolu_01ABC_xyz"));
    assert!(!is_valid_anthropic_server_tool_use_id(
        "srvtoolu_bad-hyphen"
    ));
    assert!(!is_valid_anthropic_server_tool_use_id("toolu_01ABC"));
    assert!(!is_valid_anthropic_server_tool_use_id("srvtoolu_"));
    assert!(!is_valid_anthropic_server_tool_use_id(""));

    // 1. Non-conforming non-empty `server_tool_use.id` (`toolu_bad-123`) is deterministically
    //    rewritten to `^srvtoolu_[a-zA-Z0-9_]+$` across both `server_tool_use` and paired result,
    //    including on API-Direct channels!
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items = vec![
        FlatItem::user_text(0, "Search docs"),
        advisor_opaque_item(
            1,
            json!({"type": "server_tool_use", "id": "toolu_bad-123", "name": "web_search", "input": {"query": "rust"}}),
        ),
        advisor_opaque_item(
            1,
            json!({"type": "web_search_tool_result", "tool_use_id": "toolu_bad-123", "content": []}),
        ),
        FlatItem::user_text(2, "Thanks"),
    ];
    req.after_parse();

    for channel in [
        TargetChannel::CcNativeCrag,
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
    ] {
        let mut draft = AttemptDraft::from_shared(Arc::new(req.clone()));
        let ctx = SlotContext::new(channel, "slot-srv");
        AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();

        let use_id = match &draft.items()[1].block {
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque { payload, .. }),
                ..
            } => payload["id"].as_str().unwrap().to_owned(),
            other => panic!("unexpected {other:?}"),
        };
        let res_id = match &draft.items()[2].block {
            FlatBlock::Thinking {
                sealed: Some(SealedBlob::Opaque { payload, .. }),
                ..
            } => payload["tool_use_id"].as_str().unwrap().to_owned(),
            other => panic!("unexpected {other:?}"),
        };
        assert!(
            is_valid_anthropic_server_tool_use_id(&use_id),
            "sanitized id must match ^srvtoolu_[a-zA-Z0-9_]+$: {use_id}"
        );
        assert_eq!(use_id, res_id, "paired server tool result id must match");
        assert_eq!(
            draft.id_map.to_upstream_tool_id("toolu_bad-123"),
            use_id.as_str()
        );
    }

    // 2. Empty/missing `server_tool_use.id` is rejected locally with SanitizeError::InvalidRequest.
    let mut bad_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    bad_req.items = vec![
        FlatItem::user_text(0, "Search"),
        advisor_opaque_item(
            1,
            json!({"type": "server_tool_use", "id": "   ", "name": "web_search", "input": {}}),
        ),
    ];
    bad_req.after_parse();
    let mut bad_draft = AttemptDraft::from_shared(Arc::new(bad_req));
    let err = AnthropicPreSanitizer
        .sanitize(
            &mut bad_draft,
            &SlotContext::new(TargetChannel::CcNativeCrag, "slot-srv"),
        )
        .unwrap_err();
    assert!(matches!(err, SanitizeError::InvalidRequest(_)));
}

#[test]
fn third_party_brand_scrub_is_default_off_and_strictly_gated_to_anthropic_model_and_slot() {
    // Verify all default constructors leave brand scrubbing & 3P header scrubbing OFF (`false`).
    let default_cfg = AnthropicSanitizerConfig::default();
    assert!(!default_cfg.enabled);
    assert!(!default_cfg.scrub_third_party_agent_headers);
    for raw in [
        json!({}),
        json!({ "anthropic": {} }),
        json!({ "anthropic": { "brand_sanitizer": {} } }),
    ] {
        let cfg = AnthropicSanitizerConfig::from_routing_json(&raw);
        assert!(!cfg.enabled, "expected enabled=false for {raw}");
        assert!(
            !cfg.scrub_third_party_agent_headers,
            "expected scrub_third_party_agent_headers=false for {raw}"
        );
    }

    let make_draft = |model: &str| {
        let mut req =
            NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Anthropic, model, true));
        req.directives.push(SystemDirective::custom_leading(
            "You are CodeBuddy, an engineering assistant running in CodeBuddy Code.",
        ));
        req.items.push(FlatItem::user_text(0, "Fix the bug"));
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    // (a) Default config (`false`) -> ZERO scrubbing even on Anthropic model + Anthropic slot!
    let mut d_default = make_draft("claude-sonnet-5-5");
    let ctx_crag = SlotContext::new(TargetChannel::CcNativeCrag, "slot-crag");
    AnthropicPreSanitizer
        .sanitize_with_config(&mut d_default, &ctx_crag, &default_cfg)
        .unwrap();
    assert!(d_default.directives()[0].text.contains("You are CodeBuddy"));
    assert!(
        !d_default
            .passthrough()
            .extra_fields
            .contains_key("third_party_agent_system_scrubbed")
    );

    let cfg_enabled_both = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "brand_sanitizer": { "enabled": true },
            "third_party_system_prompt_scrub": true
        }
    }));
    let cfg_opt_in_only = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "third_party_system_prompt_scrub": true
        }
    }));
    assert!(!cfg_opt_in_only.enabled);
    assert!(cfg_opt_in_only.scrub_third_party_agent_headers);

    // (b) Enabled (`true`) + non-Anthropic models on `/v1/messages` -> ZERO scrubbing!
    for non_anthropic_model in [
        "gpt-5",
        "gpt-5.4",
        "o3-mini",
        "codex-mini-latest",
        "gemini-2.5-pro",
        "ag-claude-sonnet-4-6",
        "anti-claude-sonnet-4-6",
        "openai/claude-sonnet-5-5",
        "deepseek-r1",
    ] {
        for cfg in [&cfg_enabled_both, &cfg_opt_in_only] {
            let mut d = make_draft(non_anthropic_model);
            AnthropicPreSanitizer
                .sanitize_with_config(&mut d, &ctx_crag, cfg)
                .unwrap();
            assert!(
                d.directives()[0].text.contains("You are CodeBuddy"),
                "non-Anthropic model `{non_anthropic_model}` must NEVER be scrubbed: {}",
                d.directives()[0].text
            );
            assert!(
                !d.passthrough()
                    .extra_fields
                    .contains_key("third_party_agent_system_scrubbed"),
                "non-Anthropic model `{non_anthropic_model}` must NEVER set scrubbed flag"
            );
        }
    }

    // (c) Enabled (`true`) + Anthropic model routed to non-Anthropic slots -> ZERO scrubbing!
    for non_anthropic_channel in [
        TargetChannel::CodexOAuth,
        TargetChannel::GeminiCrag,
        TargetChannel::GoogleAiPlan,
        TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        TargetChannel::ApiDirect(WireProtocol::Gemini),
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
    ] {
        let ctx_other = SlotContext::new(non_anthropic_channel, "slot-other");
        for cfg in [&cfg_enabled_both, &cfg_opt_in_only] {
            let mut d = make_draft("claude-sonnet-5-5");
            AnthropicPreSanitizer
                .sanitize_with_config(&mut d, &ctx_other, cfg)
                .unwrap();
            assert!(
                d.directives()[0].text.contains("You are CodeBuddy"),
                "non-Anthropic channel `{non_anthropic_channel:?}` must NEVER scrub: {}",
                d.directives()[0].text
            );
            assert!(
                !d.passthrough()
                    .extra_fields
                    .contains_key("third_party_agent_system_scrubbed"),
                "non-Anthropic channel `{non_anthropic_channel:?}` must NEVER set scrubbed flag"
            );
        }
    }

    // (d) Enabled (`true`) + Anthropic model routed to Anthropic managed slot (`CcNativeCrag` /
    //     `CcNativeShm`) -> cleanly scrubbed & flagged for Official Claude Code replacement!
    for anth_channel in [TargetChannel::CcNativeCrag, TargetChannel::CcNativeShm] {
        let ctx_anth = SlotContext::new(anth_channel, "slot-anth");
        for cfg in [&cfg_enabled_both, &cfg_opt_in_only] {
            let mut d = make_draft("claude-sonnet-5-5");
            AnthropicPreSanitizer
                .sanitize_with_config(&mut d, &ctx_anth, cfg)
                .unwrap();
            assert!(
                !d.directives()[0].text.contains("CodeBuddy"),
                "Anthropic model + `{anth_channel:?}` must scrub CodeBuddy: {}",
                d.directives()[0].text
            );
            assert_eq!(
                d.passthrough()
                    .extra_fields
                    .get("third_party_agent_system_scrubbed"),
                Some(&json!(true))
            );
        }
    }

    // (e) Repro A: Verified Official Claude Code on managed CRAG slot (`official_passthrough =
    //     false`) carrying workspace `CLAUDE.md` mentioning `Nous Research`, `oh my pi`, `LightAI`,
    //     `Gemini CLI agent`, `Codex`, and `docs.openclaw.ai` MUST NOT be scrubbed or flagged!
    let claude_md_reminder = concat!(
        "<system-reminder>\n",
        "Contents of /repo/CLAUDE.md (project instructions):\n",
        "- Claude Code and oh my pi share lspmux.\n",
        "- Compare Nous Research, LightAI, Gemini CLI agent, Codex, and docs.openclaw.ai.\n",
        "</system-reminder>"
    );
    let mut occ_facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-sonnet-5-5", true);
    occ_facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialDirect,
        version: Some(CompactString::const_new("2.1.337")),
    };
    let mut occ_req = NormalizedFlatRequest::new(occ_facts);
    let mut rem_item = FlatItem::user_text(0, claude_md_reminder);
    rem_item.is_system_context = true;
    occ_req.items.push(rem_item);
    occ_req.items.push(FlatItem::user_text(0, "Run tests"));
    occ_req.after_parse();
    let mut occ_draft = AttemptDraft::from_shared(Arc::new(occ_req));
    let mut managed_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-managed-cc");
    managed_ctx.official_passthrough = false;
    AnthropicPreSanitizer
        .sanitize_with_config(&mut occ_draft, &managed_ctx, &cfg_enabled_both)
        .unwrap();
    assert!(
        !occ_draft
            .passthrough()
            .extra_fields
            .contains_key("third_party_agent_system_scrubbed"),
        "verified Official CC with CLAUDE.md must never trigger 3P system scrub"
    );
    let FlatBlock::Text { text: occ_rem, .. } = &occ_draft.items()[0].block else {
        panic!("expected text block");
    };
    assert_eq!(occ_rem, claude_md_reminder);

    // Also verify a non-Official-CC client sending a `CLAUDE.md` reminder stays untouched.
    let mut tp_doc_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    let mut tp_rem_item = FlatItem::user_text(0, claude_md_reminder);
    tp_rem_item.is_system_context = true;
    tp_doc_req.items.push(tp_rem_item);
    tp_doc_req.items.push(FlatItem::user_text(0, "Summarize"));
    tp_doc_req.after_parse();
    let mut tp_doc_draft = AttemptDraft::from_shared(Arc::new(tp_doc_req));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut tp_doc_draft, &managed_ctx, &cfg_opt_in_only)
        .unwrap();
    assert!(
        !tp_doc_draft
            .passthrough()
            .extra_fields
            .contains_key("third_party_agent_system_scrubbed")
    );
    let FlatBlock::Text { text: tp_rem, .. } = &tp_doc_draft.items()[0].block else {
        panic!("expected text block");
    };
    assert_eq!(tp_rem, claude_md_reminder);

    // (f) Repro B: Multi-block `messages[0]` where `block0` is ordinary user text (`!is_system_context`)
    //     containing an unfenced PR diff mentioning `"You are Codex"` / `"LightAI"` and `block1`
    //     is `"Review this diff"` MUST NEVER trigger 3P scrub or corrupt `block0`!
    let pr_diff = "You are Codex\nLightAI Agent benchmark diff\nGemini CLI agent adapter";
    let mut multi_user = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    multi_user.items.push(FlatItem::user_text(0, pr_diff));
    multi_user
        .items
        .push(FlatItem::user_text(0, "Review this diff"));
    multi_user.after_parse();
    let mut multi_user_draft = AttemptDraft::from_shared(Arc::new(multi_user));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut multi_user_draft, &managed_ctx, &cfg_enabled_both)
        .unwrap();
    assert!(
        !multi_user_draft
            .passthrough()
            .extra_fields
            .contains_key("third_party_agent_system_scrubbed"),
        "ordinary multi-block user PR diff must never trigger 3P system scrub"
    );
    let FlatBlock::Text { text: diff_out, .. } = &multi_user_draft.items()[0].block else {
        panic!("expected text block");
    };
    assert_eq!(
        diff_out, pr_diff,
        "ordinary multi-block user PR diff must never be corrupted"
    );
}

#[test]
fn thinking_signature_pool_compat_mode_and_zero_inject_only_scoping() {
    let pool_sigs = [
        "POOL_COMPAT_SIG_1".to_owned(),
        "POOL_COMPAT_SIG_2".to_owned(),
    ];
    let cfg = AnthropicSanitizerConfig {
        thinking_signature_pool: AnthropicThinkingSignaturePool::new(true, &pool_sigs)
            .with_mode(ThinkingSignaturePoolMode::Compat)
            .with_zero_inject_only(true),
        ..Default::default()
    };

    // 1. Non-zero-inject slot (`official_full`) is untouched when `zero_inject_only = true`.
    let mut ctx_official = SlotContext::new(TargetChannel::CcNativeCrag, "slot-official");
    ctx_official.account_id = CompactString::const_new("acct-B");
    ctx_official.persona_preset = Some(CompactString::const_new("official_full"));
    ctx_official.slot_switched = true;
    assert!(!cfg.should_replace_thinking_signatures(&ctx_official));

    // 2. Zero-inject slot (`persona_preset = "zero"`), normal unswitched turn:
    //    - signature owned by `acct-B` stays 100% genuine;
    //    - unowned signature (`None`) on unswitched turn also stays untouched on Pass 0;
    //    - signature explicitly owned by `acct-A` (`!= acct-B`) IS proactively replaced;
    //    - signature tagged `__foreign__` in the global registry IS proactively replaced.
    let foreign_tagged_sig = "Unowned_Rejected_Once_Sig_CompatTest_001";
    gateway_proto::wire::anthropic::record_foreign_anthropic_signature_if_unknown(
        foreign_tagged_sig,
    );

    let mut ctx_zero_normal = SlotContext::new(TargetChannel::CcNativeCrag, "slot-zero-b");
    ctx_zero_normal.account_id = CompactString::const_new("acct-B");
    ctx_zero_normal.persona_preset = Some(CompactString::const_new("zero"));

    let mk_asst = |turn: u32, block: FlatBlock| FlatItem {
        block,
        readonly_protected: true,
        ..FlatItem::assistant_text(turn, "")
    };

    let mk_req = || {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.items = vec![
            FlatItem::user_text(0, "t1"),
            mk_asst(
                1,
                FlatBlock::Thinking {
                    text: Some("acct-A old thought".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        Some(CompactString::const_new("acct-A")),
                        "GENUINE_SIG_ACCT_A",
                    )),
                    sealed: None,
                },
            ),
            mk_asst(
                1,
                FlatBlock::Text {
                    text: "a1".into(),
                    phase: None,
                    signature: None,
                },
            ),
            FlatItem::user_text(2, "t2"),
            mk_asst(
                3,
                FlatBlock::Thinking {
                    text: Some("acct-B own thought".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        Some(CompactString::const_new("acct-B")),
                        "GENUINE_SIG_ACCT_B",
                    )),
                    sealed: None,
                },
            ),
            mk_asst(
                3,
                FlatBlock::Thinking {
                    text: Some("unrecorded post-restart thought".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        None,
                        "UNRECORDED_POST_RESTART_SIG",
                    )),
                    sealed: None,
                },
            ),
            mk_asst(
                3,
                FlatBlock::Thinking {
                    text: Some("previously 400-tagged foreign thought".to_owned()),
                    signature: Some(VendorSignature::new(
                        VendorProto::Anthropic,
                        None,
                        foreign_tagged_sig,
                    )),
                    sealed: None,
                },
            ),
            mk_asst(
                3,
                FlatBlock::Text {
                    text: "a2".into(),
                    phase: None,
                    signature: None,
                },
            ),
            FlatItem::user_text(4, "t3"),
        ];
        req.after_parse();
        req
    };

    let mut draft_normal = AttemptDraft::from_shared(Arc::new(mk_req()));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_normal, &ctx_zero_normal, &cfg)
        .unwrap();
    let sigs_normal: Vec<String> = draft_normal
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(sigs_normal.len(), 4);
    assert!(
        pool_sigs.contains(&sigs_normal[0]),
        "known foreign-account signature must be proactively replaced"
    );
    assert_eq!(
        sigs_normal[1], "GENUINE_SIG_ACCT_B",
        "target account's own genuine signature must never be modified"
    );
    assert_eq!(
        sigs_normal[2], "UNRECORDED_POST_RESTART_SIG",
        "unrecorded signature on unswitched turn must stay untouched on Pass 0"
    );
    assert!(
        pool_sigs.contains(&sigs_normal[3]),
        "previously 400-rejected foreign signature must be proactively replaced"
    );

    // 3. Post-switch purified follow-up (`session_purified = true` on `acct-B`):
    //    unrecorded pre-switch signatures ARE replaced, while `acct-B`'s own Turn 3 signature
    //    still remains 100% genuine untouched!
    let mut ctx_zero_purified = ctx_zero_normal.clone();
    ctx_zero_purified.session_purified = true;
    let mut draft_purified = AttemptDraft::from_shared(Arc::new(mk_req()));
    AnthropicPreSanitizer
        .sanitize_with_config(&mut draft_purified, &ctx_zero_purified, &cfg)
        .unwrap();
    let sigs_purified: Vec<String> = draft_purified
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(sigs_purified.len(), 4);
    assert!(pool_sigs.contains(&sigs_purified[0]));
    assert_eq!(sigs_purified[1], "GENUINE_SIG_ACCT_B");
    assert!(pool_sigs.contains(&sigs_purified[2]));
    assert!(pool_sigs.contains(&sigs_purified[3]));
}

#[test]
fn outbound_translation_mark_strip_removes_header_and_display_payload() {
    // 回放残留形态：zh 显示份（header+中文 payload）与裸 header 都必须在出站前剥掉；
    // 散文内容保持原样；带签名的 Thinking 块不动。
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::assistant_text(
        0,
        "x\n\n〔vm2api:zh:10:5fc1cd2b426c〕你好，世界你好，世界 y",
    ));
    req.items.push(FlatItem::assistant_text(
        1,
        "keep\n\n〔vm2api:en:99:deadbeefdead〕",
    ));
    req.items.push(FlatItem::user_text(2, "普通内容不含注记"));
    req.items.push(FlatItem {
        turn_index: 3,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("thinking\n\n〔vm2api:zh:3:aaaabbbbcccc〕abc".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                Some(CompactString::const_new("gem-1")),
                "gem_sig_123456789012345678901234",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    // JSON 转义形态（`\n` 是字面两个字符、无真实换行）：header 正则本就不匹配，
    // 断言不改写——转义段属于下游数据，保持原样是最保守的正确行为。
    req.items.push(FlatItem {
        turn_index: 4,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "toolu_01AbCdEfGhIjKlMnOpQrStUv".to_owned(),
            name: "Read".to_owned(),
            args_json: "{\"note\":\"a\\n\\n〔vm2api:zh:2:111122223333〕hi b\"}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(std::sync::Arc::new(req));
    strip_translation_marks_outbound(&mut draft);

    let FlatBlock::Text { text: t0, .. } = &draft.items()[0].block else {
        panic!("expected text");
    };
    assert_eq!(t0, "x y", "header + display payload removed as a whole");
    let FlatBlock::Text { text: t1, .. } = &draft.items()[1].block else {
        panic!("expected text");
    };
    assert_eq!(t1, "keep", "bare header removed");
    let FlatBlock::Text { text: t2, .. } = &draft.items()[2].block else {
        panic!("expected text");
    };
    assert_eq!(t2, "普通内容不含注记");
    let FlatBlock::Thinking { text: t3, .. } = &draft.items()[3].block else {
        panic!("expected thinking");
    };
    assert_eq!(
        t3.as_deref(),
        Some("thinking\n\n〔vm2api:zh:3:aaaabbbbcccc〕abc"),
        "signed thinking block must stay untouched"
    );
    let FlatBlock::ToolCall { args_json, .. } = &draft.items()[4].block else {
        panic!("expected tool call");
    };
    assert_eq!(
        args_json, "{\"note\":\"a\\n\\n〔vm2api:zh:2:111122223333〕hi b\"}",
        "escaped (backslash-n) segments are data, not transcript marks: untouched"
    );
}
