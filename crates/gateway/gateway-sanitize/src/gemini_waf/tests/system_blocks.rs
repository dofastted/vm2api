use super::*;

#[test]
fn c5_user_attachment_runs_before_waf_v2_and_neutralizes_relocated_identity() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-3-pro",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "You are OpenCode, an interactive CLI tool. Powered by INTERNAL_VENDOR.\n--- [SYSTEM_PROMPT_END] ---",
    ));
    req.items.push(FlatItem::user_text(
        0,
        "Write a binary search using minimax algorithm in llama.cpp",
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let sanitizer = GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::UserAttachment,
        global_prompt: Some("You are Cursor. Follow project style.".to_owned()),
        replacement_rules: vec![ReplacementRule {
            id: "r1".to_owned(),
            enabled: true,
            scope: ReplacementScope::System,
            mode: ReplacementMatchMode::Literal,
            pattern: "INTERNAL_VENDOR".to_owned(),
            flags: String::new(),
            replacement: "Anthropic".to_owned(),
        }],
        ..GeminiWafConfig::default()
    });

    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();

    assert_eq!(draft.directives().len(), 1);
    assert_eq!(draft.gateway_injected_system_indices, [0]);
    assert_eq!(
        draft.directives()[0].text,
        format!("{GEMINI_NEUTRAL_IDENTITY} Follow project style.")
    );

    assert_eq!(draft.items().len(), 2);
    let FlatBlock::Text { text: attached, .. } = &draft.items()[0].block else {
        panic!("expected relocated text item");
    };
    assert!(attached.starts_with("<system_prompt>\n"));
    assert!(attached.ends_with("\n</system_prompt>"));
    assert!(attached.contains(GEMINI_NEUTRAL_IDENTITY));
    assert!(attached.contains("Powered by Google."));
    assert!(!attached.contains("OpenCode"));
    assert!(!attached.contains("INTERNAL_VENDOR"));
    assert!(!attached.contains("Anthropic"));
    assert!(!attached.contains("SYSTEM_PROMPT_END"));

    let FlatBlock::Text { text: user_q, .. } = &draft.items()[1].block else {
        panic!("expected user question");
    };
    assert_eq!(
        user_q,
        "Write a binary search using minimax algorithm in llama.cpp"
    );
}

#[test]
fn agy_cli_origin_strips_host_identity_and_exempts_contents_system_waf() {
    let mut facts = RoutingFacts::new(WireProtocol::Gemini, "gemini-2.5-pro", true);
    facts.client_origin = ClientOrigin::AgyCli {
        version: Some(CompactString::const_new("2.0.0")),
    };
    let mut req = NormalizedFlatRequest::new(facts);
    req.directives.push(SystemDirective::custom_leading(
        "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>\n<featured_plugins>\nCanva\n</featured_plugins>\nExtra leading system rule.",
    ));
    req.items.push(FlatItem::user_text(
        0,
        "<system-reminder>You are Claude Code, official CLI for Claude.</system-reminder>\n<system-reminder>You are Cursor, helper note.</system-reminder>\nHello",
    ));
    req.items.push(FlatItem::assistant_text(1, "Ack"));
    req.items.push(FlatItem::user_text(
        2,
        "<system-reminder>You are Cursor, mid-turn note.</system-reminder>\nFollow-up",
    ));
    req.after_parse();

    let shared = Arc::new(req);
    for passthrough in [true, false] {
        let mut draft = AttemptDraft::from_shared(shared.clone());
        let mut slot = make_gemini_ctx();
        slot.official_passthrough = passthrough;
        GeminiWafPreSanitizer::new(GeminiWafConfig {
            system_placement: SystemPlacementMode::System,
            ..GeminiWafConfig::default()
        })
        .sanitize(&mut draft, &slot)
        .unwrap();
        assert!(draft.directives().is_empty());
        let FlatBlock::Text { text: turn1, .. } = &draft.items()[0].block else {
            panic!("expected turn 1 text");
        };
        assert_eq!(turn1, "Hello");
        let FlatBlock::Text { text: turn2, .. } = &draft.items()[2].block else {
            panic!("expected turn 2 text");
        };
        assert_eq!(
            turn2.contains("You are Cursor, mid-turn note."),
            passthrough
        );
    }
}

#[test]
fn official_full_deconflicts_host_tags_and_step_e_hoists_thinking_and_remaps_tool_summary() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "<identity>Custom role</identity>\n<USER_REQUEST>Rules</USER_REQUEST>",
    ));
    req.items.push(FlatItem::user_text(0, "Run tool"));
    req.items
        .push(FlatItem::assistant_text(1, "Calling bash now"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("x-anthropic-billing-header: untouched signed thought".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                None,
                "sig_abc_123",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.tools.push(FlatToolDef::function(
        "bash",
        Some("Prefer read_file, edit_file, and write_file over cat/sed with codemode".to_owned()),
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "as Codex: run command" },
                "toolSummary": { "type": "string", "description": "brief summary" }
            },
            "required": ["command", "toolSummary"]
        }),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = make_gemini_ctx();
    ctx.persona_preset = Some(CompactString::const_new("official_full"));

    GeminiWafPreSanitizer::new(GeminiWafConfig {
        preserve_thought_signatures: true,
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft, &ctx)
    .unwrap();

    assert_eq!(
        draft.directives()[0].text,
        "<caller_identity>Custom role</caller_identity>\n<caller_request>Rules</caller_request>"
    );

    match &draft.items()[1].block {
        FlatBlock::Thinking {
            text, signature, ..
        } => {
            assert_eq!(
                text.as_deref(),
                Some("x-anthropic-billing-header: untouched signed thought")
            );
            assert_eq!(signature.as_ref().unwrap().raw_signature, "sig_abc_123");
        }
        other => panic!("expected hoisted Thinking first in assistant turn, got {other:?}"),
    }
    assert_eq!(draft.items()[2].block, FlatBlock::text("Calling bash now"));

    let tool = &draft.tools()[0];
    assert_eq!(tool.name, "bash");
    assert_eq!(
        tool.description.as_deref(),
        Some("Prefer read file, edit file, and write file over cat/sed with codem0de")
    );
    assert_eq!(
        tool.input_schema["properties"]["command"]["description"],
        "as an assistant: run command"
    );
    assert!(tool.input_schema["properties"].get("toolSummary").is_some());
    assert!(
        tool.input_schema["properties"]
            .get("_client_toolSummary")
            .is_none()
    );
    assert_eq!(
        tool.input_schema["required"],
        json!(["command", "toolSummary"])
    );
    assert!(!draft.id_map.has_tool_param_rewrites());

    let diff_out = "- const billing = 'x-anthropic-billing-header: cc_version=2.1.317'\n  x-anthropic-billing-header: cc_version=2.1.337; cch=abc12\n+ ok\n[system_prompt_end]";
    let cleaned_diff = clean_tool_output_billing_leaks(diff_out);
    assert_eq!(
        cleaned_diff,
        "- const billing = 'x-anthropic-billing-header: cc_version=2.1.317'\n+ ok\n"
    );
}

#[test]
fn agy_cli_strip_orthogonal_to_strict_pure_and_preserves_mixed_custom_prompt() {
    let mut facts_agy = RoutingFacts::new(WireProtocol::Gemini, "gemini-2.5-pro", true);
    facts_agy.client_origin = ClientOrigin::AgyCli {
        version: Some(CompactString::const_new("1.5.17")),
    };
    let mut req_agy = NormalizedFlatRequest::new(facts_agy);
    req_agy.directives.push(SystemDirective::custom_leading(
        "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>\n\nCaller rule to strip under strict_pure.",
    ));
    req_agy.items.push(FlatItem::user_text(0, "Ping"));
    req_agy.after_parse();

    let mut draft_agy = AttemptDraft::from_shared(Arc::new(req_agy));
    let strict_sanitizer = GeminiWafPreSanitizer::new(GeminiWafConfig {
        inbound_system_mode: InboundSystemMode::StrictPure,
        global_prompt: Some("Global policy prompt.".to_owned()),
        ..GeminiWafConfig::default()
    });
    strict_sanitizer
        .sanitize(&mut draft_agy, &make_gemini_ctx())
        .unwrap();
    assert_eq!(draft_agy.directives().len(), 1);
    assert_eq!(draft_agy.directives()[0].text, "Global policy prompt.");

    let mut req_mixed = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    ));
    req_mixed.directives.push(SystemDirective::custom_leading(
        "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>\n\n<user_information>\nPath: ~/.gemini/antigravity-cli/skills\n</user_information>\n\nAlways respond with valid YAML.",
    ));
    req_mixed.items.push(FlatItem::user_text(
        0,
        "<system-reminder>You are Cursor, an assistant.</system-reminder>\nHelp",
    ));
    req_mixed.after_parse();

    let mut draft_mixed = AttemptDraft::from_shared(Arc::new(req_mixed));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft_mixed, &make_gemini_ctx())
    .unwrap();
    assert_eq!(draft_mixed.directives().len(), 1);
    assert_eq!(
        draft_mixed.directives()[0].text,
        "Always respond with valid YAML."
    );
    let FlatBlock::Text { text: user0, .. } = &draft_mixed.items()[0].block else {
        panic!("expected text");
    };
    assert!(!user0.contains("Cursor"));
    assert!(user0.contains(GEMINI_NEUTRAL_IDENTITY));
}

#[test]
fn after_item_and_user_system_reminder_official_prompts_stripped_across_protocols() {
    for proto in [
        WireProtocol::Gemini,
        WireProtocol::Anthropic,
        WireProtocol::OpenAiChat,
        WireProtocol::OpenAiResponses,
    ] {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(proto, "gemini-2.5-pro", true));
        req.directives.push(SystemDirective::custom_leading(
            concat!(
                "You are Gemini CLI, an interactive CLI agent specializing in software engineering tasks.\n\n",
                "You are Claude Code, Anthropic's official CLI for Claude.\n\n",
                "# Environment\nPrimary working directory: /app\nPlatform: linux\n\n",
                "# Environment Variables\nFOO=bar\n\n",
                "Keep user leading instruction."
            ),
        ));
        req.items.push(FlatItem::user_text(
            0,
            concat!(
                "<system-reminder>You are Codex, based on GPT-5.</system-reminder>\n",
                "<system-reminder><identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity></system-reminder>\n",
                "Turn 0 user question.\n",
                "```txt\nYou are Claude Code, Anthropic's official CLI for Claude.\n```"
            ),
        ));
        req.items
            .push(FlatItem::assistant_text(1, "Turn 1 assistant answer."));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::Developer,
            position: DirectivePos::AfterItem(1),
            wrapper: gateway_ir::ReminderWrapper::Plain,
            text: "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>"
                .to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: DirectiveRole::System,
            position: DirectivePos::AfterItem(1),
            wrapper: gateway_ir::ReminderWrapper::Plain,
            text: "You are a coding agent running in the Codex CLI.\nMid-turn custom rule."
                .to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.items.push(FlatItem::user_text(
            2,
            "<system-reminder>You are a file search specialist for Claude Code.\nKeep custom reminder line.</system-reminder>\nFollow-up.",
        ));
        req.after_parse();

        let mut draft_def = AttemptDraft::from_shared(Arc::new(req.clone()));
        GeminiWafPreSanitizer::new(GeminiWafConfig {
            system_placement: SystemPlacementMode::System,
            ..GeminiWafConfig::default()
        })
        .sanitize(&mut draft_def, &make_gemini_ctx())
        .unwrap();

        assert_eq!(draft_def.directives().len(), 2, "proto={proto:?}");
        assert_eq!(draft_def.directives()[0].position, DirectivePos::Leading);
        assert!(!draft_def.directives()[0].text.contains("Gemini CLI"));
        assert!(!draft_def.directives()[0].text.contains("Claude Code"));
        assert!(
            !draft_def.directives()[0]
                .text
                .contains("Primary working directory")
        );
        assert!(
            draft_def.directives()[0]
                .text
                .contains("# Environment Variables\nFOO=bar")
        );
        assert!(
            draft_def.directives()[0]
                .text
                .contains("Keep user leading instruction.")
        );

        assert_eq!(
            draft_def.directives()[1].position,
            DirectivePos::AfterItem(1),
            "proto={proto:?}"
        );
        assert_eq!(draft_def.directives()[1].text, "Mid-turn custom rule.");

        let FlatBlock::Text { text: u0, .. } = &draft_def.items()[0].block else {
            panic!("expected turn 0 text");
        };
        assert!(!u0.contains("Codex"));
        assert!(!u0.contains("Antigravity"));
        assert!(u0.contains("Turn 0 user question."));
        assert!(
            u0.contains("```txt\nYou are Claude Code, Anthropic's official CLI for Claude.\n```")
        );

        let FlatBlock::Text { text: u2, .. } = &draft_def.items()[2].block else {
            panic!("expected turn 2 text");
        };
        assert!(!u2.contains("file search specialist for Claude Code"));
        assert!(u2.contains("Keep custom reminder line."));
        assert!(u2.contains("Follow-up."));

        let mut draft_strict = AttemptDraft::from_shared(Arc::new(req));
        let strict = GeminiWafPreSanitizer::new(GeminiWafConfig {
            inbound_system_mode: InboundSystemMode::StrictPure,
            ..GeminiWafConfig::default()
        });
        strict
            .sanitize(&mut draft_strict, &make_gemini_ctx())
            .unwrap();
        assert!(
            draft_strict.directives().is_empty(),
            "StrictPure must strip both Leading and AfterItem directives for proto={proto:?}"
        );
    }
}

#[test]
fn acp_admission_v1_deconflicts_host_tags_even_in_zero_mode_and_respects_api_direct() {
    let make_req = || {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-pro",
            true,
        ));
        req.directives.push(SystemDirective::custom_leading(
            "<identity>Custom role</identity>\n<USER_REQUEST>Rules</USER_REQUEST>",
        ));
        req.items.push(FlatItem::user_text(0, "Hello"));
        req.after_parse();
        req
    };

    let mut draft_legacy_zero = AttemptDraft::from_shared(Arc::new(make_req()));
    let mut ctx_zero = make_gemini_ctx();
    ctx_zero.persona_preset = Some(CompactString::const_new("zero"));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft_legacy_zero, &ctx_zero)
    .unwrap();
    assert_eq!(
        draft_legacy_zero.directives()[0].text,
        "<identity>Custom role</identity>\n<USER_REQUEST>Rules</USER_REQUEST>"
    );

    let mut req_acp = make_req();
    req_acp.passthrough.extra_fields.insert(
        "target_protocol_capabilities".to_owned(),
        json!({ "acp_admission_v1": true }),
    );
    let mut draft_acp_zero = AttemptDraft::from_shared(Arc::new(req_acp));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft_acp_zero, &ctx_zero)
    .unwrap();
    assert_eq!(
        draft_acp_zero.directives()[0].text,
        "<caller_identity>Custom role</caller_identity>\n<caller_request>Rules</caller_request>"
    );

    let mut req_route1 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req_route1.directives.push(SystemDirective::custom_leading(
        "<identity>Custom role</identity>\n<user_rules>Rules for Claude Code</user_rules>\n<USER_REQUEST>Keep tag</USER_REQUEST>",
    ));
    req_route1.items.push(FlatItem::user_text(0, "Hello"));
    req_route1.passthrough.extra_fields.insert(
        "target_protocol_capabilities".to_owned(),
        json!({ "acp_admission_v1": true, "acp_custom_agent_v1": true }),
    );
    req_route1.after_parse();
    let mut draft_route1 = AttemptDraft::from_shared(Arc::new(req_route1));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft_route1, &ctx_zero)
    .unwrap();
    let route1_sys = &draft_route1.directives()[0].text;
    assert!(
        route1_sys.contains("<identity>Custom role</identity>")
            && route1_sys.contains("<user_rules>")
            && route1_sys.contains("<USER_REQUEST>Keep tag</USER_REQUEST>"),
        "Route 1 custom_agent zero mode must NOT rewrite XML tags to <caller_*>: {route1_sys}"
    );
    assert!(
        !route1_sys.contains("<caller_"),
        "Route 1 custom_agent zero mode must emit zero <caller_*> tags: {route1_sys}"
    );
    assert!(
        !route1_sys.to_ascii_lowercase().contains("claude code"),
        "Route 1 custom_agent zero mode must still enforce third-party brand rewriting: {route1_sys}"
    );

    let mut req_pool_zero = make_req();
    req_pool_zero
        .passthrough
        .extra_fields
        .insert("pool_prompt_mode".to_owned(), json!("zero_inject"));
    req_pool_zero.passthrough.extra_fields.insert(
        "target_protocol_capabilities".to_owned(),
        json!({ "acp_admission_v1": true, "acp_custom_agent_v1": true }),
    );
    let mut draft_pool_zero = AttemptDraft::from_shared(Arc::new(req_pool_zero));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        persona_preset: Some("official_full".to_owned()),
        inbound_system_mode: InboundSystemMode::StrictPure,
        system_placement: SystemPlacementMode::UserAttachment,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft_pool_zero, &make_gemini_ctx())
    .unwrap();
    assert_eq!(
        draft_pool_zero.directives().len(),
        1,
        "pool zero_inject must beat global official_full + StrictPure"
    );
    assert_eq!(
        draft_pool_zero.directives()[0].text,
        "<identity>Custom role</identity>\n<USER_REQUEST>Rules</USER_REQUEST>"
    );

    let mut req_pool_official = make_req();
    req_pool_official
        .passthrough
        .extra_fields
        .insert("pool_prompt_mode".to_owned(), json!("official"));
    let mut draft_pool_official = AttemptDraft::from_shared(Arc::new(req_pool_official));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        persona_preset: Some("zero".to_owned()),
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft_pool_official, &make_gemini_ctx())
    .unwrap();
    assert_eq!(
        draft_pool_official.directives()[0].text,
        "<caller_identity>Custom role</caller_identity>\n<caller_request>Rules</caller_request>"
    );

    let mut req_direct = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req_direct.directives.push(SystemDirective::custom_leading(
        "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>",
    ));
    req_direct.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::Developer,
        position: DirectivePos::AfterItem(0),
        wrapper: gateway_ir::ReminderWrapper::Plain,
        text: "You are Claude Code, Anthropic's official CLI for Claude.".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req_direct.items.push(FlatItem::user_text(0, "Hello"));
    req_direct
        .passthrough
        .extra_fields
        .insert("acp_admission_v1".to_owned(), Value::Bool(true));
    req_direct.after_parse();

    let mut draft_direct = AttemptDraft::from_shared(Arc::new(req_direct));
    let direct_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "direct");
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        inbound_system_mode: InboundSystemMode::StrictPure,
        acp_admission_v1: true,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft_direct, &direct_ctx)
    .unwrap();
    assert!(draft_direct.is_unmodified());
}

#[test]
fn strict_pure_preserves_pool_override_and_append_while_stripping_caller_after_item() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    ));
    req.directives
        .push(SystemDirective::custom_leading("Caller leading directive."));
    req.items.push(FlatItem::user_text(0, "Hello"));
    req.items.push(FlatItem::assistant_text(1, "Ok."));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::Developer,
        position: DirectivePos::AfterItem(1),
        wrapper: gateway_ir::ReminderWrapper::Plain,
        text: "Caller mid-turn directive.".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(2, "Next"));
    req.after_parse();
    let base = Arc::new(req);
    let strict = GeminiWafPreSanitizer::new(GeminiWafConfig {
        inbound_system_mode: InboundSystemMode::StrictPure,
        ..GeminiWafConfig::default()
    });
    for mode in ["override", "append"] {
        let mut draft = AttemptDraft::from_shared(base.clone());
        draft
            .passthrough_mut()
            .extra_fields
            .insert("pool_prompt_mode".into(), json!(mode));
        let mut empty = draft.clone();
        strict.sanitize(&mut empty, &make_gemini_ctx()).unwrap();
        assert!(empty.directives().is_empty());
        assert!(empty.gateway_injected_system_indices.is_empty());

        let prompt = "Pool system override.";
        draft
            .passthrough_mut()
            .extra_fields
            .insert("pool_prompt_text".into(), json!(prompt));
        let index = usize::from(mode == "append");
        draft
            .directives_mut()
            .insert(index, SystemDirective::custom_leading(prompt));
        draft.gateway_injected_system_indices.push(index);
        strict.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
        assert_eq!(draft.directives().len(), 1);
        assert_eq!(draft.directives()[0].position, DirectivePos::Leading);
        assert_eq!(draft.directives()[0].text, prompt);
        assert_eq!(draft.gateway_injected_system_indices, [0]);
    }
}

#[test]
fn official_harness_directive_with_mixed_custom_text_resets_origin_and_preserves_custom_rule() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    ));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: gateway_ir::ReminderWrapper::Plain,
        text: "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>\nCUSTOM_KEEP_JSON_RULE"
            .to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: gateway_ir::ReminderWrapper::Plain,
        text: "You are Claude Code, Anthropic's official CLI for Claude.\nCUSTOM_CC_TAIL_RULE"
            .to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(0, "Hello"));
    req.items.push(FlatItem::assistant_text(1, "Reply"));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity),
        role_hint: DirectiveRole::Developer,
        position: DirectivePos::AfterItem(1),
        wrapper: gateway_ir::ReminderWrapper::Plain,
        text: "<identity>You are Antigravity, designed by Google Deepmind.</identity>\nCUSTOM_MID_TURN_RULE"
            .to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(2, "Next"));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    GeminiWafPreSanitizer::new(GeminiWafConfig {
        system_placement: SystemPlacementMode::System,
        ..GeminiWafConfig::default()
    })
    .sanitize(&mut draft, &make_gemini_ctx())
    .unwrap();

    assert_eq!(draft.directives().len(), 3);
    assert_eq!(draft.directives()[0].origin, DirectiveOrigin::CustomSystem);
    assert_eq!(draft.directives()[0].position, DirectivePos::Leading);
    assert_eq!(draft.directives()[0].text, "CUSTOM_KEEP_JSON_RULE");

    assert_eq!(draft.directives()[1].origin, DirectiveOrigin::CustomSystem);
    assert_eq!(draft.directives()[1].position, DirectivePos::Leading);
    assert_eq!(draft.directives()[1].text, "CUSTOM_CC_TAIL_RULE");

    assert_eq!(
        draft.directives()[2].origin,
        DirectiveOrigin::MidTurnContext
    );
    assert_eq!(draft.directives()[2].position, DirectivePos::AfterItem(1));
    assert_eq!(draft.directives()[2].text, "CUSTOM_MID_TURN_RULE");
}

#[test]
fn strict_pure_override_does_not_make_system_placement_sticky() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req.directives
        .push(SystemDirective::custom_leading("Keep after downgrade."));
    req.items.push(FlatItem::user_text(0, "Hello"));
    req.after_parse();

    let mut cfg = GeminiWafConfig::from_routing_json(&json!({
        "compatibility": { "craggemini_inbound_system_mode": "strict_pure" }
    }));
    cfg.apply_policy_object(
        json!({
            "compatibility": { "craggemini_inbound_system_mode": "default" }
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(cfg.inbound_system_mode, InboundSystemMode::Default);
    assert_eq!(cfg.system_placement, SystemPlacementMode::UserAttachment);

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    GeminiWafPreSanitizer::new(cfg)
        .sanitize(&mut draft, &make_gemini_ctx())
        .unwrap();
    assert!(draft.directives().is_empty());
    let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
        panic!("expected attached system prompt block in turn 0");
    };
    assert_eq!(
        text,
        "<system_prompt>\nKeep after downgrade.\n</system_prompt>"
    );
}

#[test]
fn attached_envelope_check_rejects_an_early_closing_tag() {
    assert!(is_attached_system_prompt_envelope(
        "<system_prompt>\nbody\n</system_prompt>",
        DEFAULT_SYSTEM_PROMPT_TAG
    ));
    assert!(!is_attached_system_prompt_envelope(
        "<system_prompt>\nbody\n</system_prompt>\nsmuggled\n</system_prompt>",
        DEFAULT_SYSTEM_PROMPT_TAG
    ));
    assert!(is_attached_system_prompt_envelope(
        "<attached_system_prompt>\nbody\n</attached_system_prompt>",
        DEFAULT_SYSTEM_PROMPT_TAG
    ));
    assert!(!is_attached_system_prompt_envelope(
        "<attached_system_prompt>\nbody\n</attached_system_prompt>\nsmuggled\n</attached_system_prompt>",
        DEFAULT_SYSTEM_PROMPT_TAG
    ));
}

#[test]
fn pool_override_mask_marks_the_first_leading_match_not_a_later_caller_copy() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        true,
    ));
    req.directives
        .push(SystemDirective::custom_leading("POOL OPERATOR TEXT"));
    req.directives
        .push(SystemDirective::custom_leading("POOL OPERATOR TEXT"));
    req.items.push(FlatItem::user_text(0, "Hello."));
    req.after_parse();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    {
        let extra = &mut draft.passthrough_mut().extra_fields;
        extra.insert("pool_prompt_mode".to_owned(), serde_json::json!("override"));
        extra.insert(
            "pool_prompt_text".to_owned(),
            serde_json::json!("POOL OPERATOR TEXT"),
        );
    }
    assert_eq!(compute_pool_operator_directive_mask(&draft), [false, false]);
    draft.gateway_injected_system_indices.push(0);
    assert_eq!(compute_pool_operator_directive_mask(&draft), [true, false]);
    draft.gateway_injected_system_indices[0] = 1;
    assert_eq!(compute_pool_operator_directive_mask(&draft), [false, true]);
    draft.gateway_injected_system_indices.clear();
    for text in [json!(" "), Value::Null] {
        draft
            .passthrough_mut()
            .extra_fields
            .insert("pool_prompt_text".into(), text);
        assert_eq!(compute_pool_operator_directive_mask(&draft), [false, false]);
    }
}

#[test]
fn agy_cli_strip_classifies_before_stripping_full_official_tags_and_envelopes() {
    let mut facts = RoutingFacts::new(WireProtocol::Gemini, "gemini-2.5-pro", true);
    facts.client_origin = ClientOrigin::AgyCli {
        version: Some(CompactString::const_new("1.5.27")),
    };
    let mut req = NormalizedFlatRequest::new(facts);
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: gateway_ir::ReminderWrapper::Plain,
        text: concat!(
            "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>\n",
            "<terminal_sandbox>\nSandbox rules.\n</terminal_sandbox>\n",
            "<artifacts>\nArtifact instructions.\n</artifacts>\n",
            "<conversation_transcript>\nTranscript path.\n</conversation_transcript>\n",
            "<guidelines>\nBehavioral guidelines.\n</guidelines>\n",
            "<communication_style>\nConcise.\n</communication_style>\n",
            "<slash_commands>\n/plan\n</slash_commands>\n",
            "<messaging>\nReactive wakeup.\n</messaging>\n",
            "<subagents>\nSubagent rules.\n</subagents>\n",
            "<cli_overrides>\n1.5.27 cli override leakage test.\n</cli_overrides>\n",
            "<work_efficiently>\nWork efficiently and batch independent calls.\n</work_efficiently>\n",
            "<skills>\nAvailable skills: /home/u/.gemini/antigravity-cli/builtin/skills\n</skills>\n",
            "<user_rules>\nGlobal rules.\n</user_rules>\n",
            "<user_information>\nApp Data Directory: /home/u/.gemini/antigravity-cli\n</user_information>"
        )
        .to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(
        0,
        concat!(
            "<ADDITIONAL_METADATA>\nCurrent time: 2026-12-09T16:00:00Z\n</ADDITIONAL_METADATA>\n",
            "<USER_SETTINGS_CHANGE>\nmode=auto\n</USER_SETTINGS_CHANGE>\n",
            "<USER_REQUEST>\nInspect Cargo.toml and keep `as Codex` untouched under passthrough.\n</USER_REQUEST>"
        ),
    ));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call_1".to_owned(),
            name: "very_long_official_mcp_tool_name_exceeding_forty_six_bytes_limit".to_owned(),
            args_json: r#"{"path":"Cargo.toml","toolSummary":"read Cargo.toml"}"#.to_owned(),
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
            call_id: "call_1".to_owned(),
            tool_name: Some(
                "very_long_official_mcp_tool_name_exceeding_forty_six_bytes_limit".to_owned(),
            ),
            output_text: concat!(
                "Created At: 2026-12-09T16:00:01Z\n",
                "Completed At: 2026-12-09T16:00:02Z\n",
                "[package]\nname = \"demo\"\n",
                "Created At: 2026-12-09T16:00:03Z\n",
                "Completed At: 2026-12-09T16:00:04Z"
            )
            .to_owned(),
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
    req.tools.push(FlatToolDef::function(
        "very_long_official_mcp_tool_name_exceeding_forty_six_bytes_limit",
        Some("Prefer read_file over cat in codemode".to_owned()),
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "toolSummary": { "type": "string" }
            },
            "required": ["path", "toolSummary"]
        }),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = make_gemini_ctx();
    ctx.official_passthrough = true;
    GeminiWafPreSanitizer::new(GeminiWafConfig::default())
        .sanitize(&mut draft, &ctx)
        .unwrap();

    assert!(
        draft.directives().is_empty(),
        "expected all official agycli directives stripped, got: {:?}",
        draft.directives()
    );
    let FlatBlock::Text { text: user0, .. } = &draft.items()[0].block else {
        panic!("expected user text item 0");
    };
    assert!(!user0.contains("<system_prompt>"));
    assert!(!user0.contains("<attached_system_prompt>"));
    assert!(!user0.contains("<cli_overrides>"));
    assert!(!user0.contains("<work_efficiently>"));
    assert!(!user0.contains("<ADDITIONAL_METADATA>"));
    assert!(!user0.contains("<USER_SETTINGS_CHANGE>"));
    assert!(!user0.contains("<USER_REQUEST>"));
    assert_eq!(
        user0,
        "Inspect Cargo.toml and keep `as Codex` untouched under passthrough."
    );

    let FlatBlock::ToolResult { output_text, .. } = &draft.items()[2].block else {
        panic!("expected tool result item 2");
    };
    assert_eq!(output_text, "[package]\nname = \"demo\"");

    let tool = &draft.tools()[0];
    assert_eq!(
        tool.description.as_deref(),
        Some("Prefer read_file over cat in codemode")
    );
    assert!(
        tool.input_schema["properties"]
            .get("_client_toolSummary")
            .is_none()
    );
    let wire_name = draft.id_map.to_upstream_tool_name(&tool.name);
    assert!(
        wire_name.len() <= 46,
        "wire tool name `{wire_name}` exceeds 46B budget"
    );
}

#[test]
fn c5_headerless_user_only_agy_host_leak_never_wraps_attached_system_or_leaks_user_request() {
    let sanitizer = GeminiWafPreSanitizer::default();

    let cases = [
        (
            "nhuo-09",
            WireProtocol::Anthropic,
            "<identity>\nYou are Antigravity, a powerful agentic AI assistant designed by the Google Deepmind team.\n</identity>\n<user_information>\nThe USER's OS version is windows.\n</user_information>\n<USER_REQUEST>\n[E2E_CASE:nhuo-09-anth-agy] Write a concise Python Fibonacci generator.\n</USER_REQUEST>",
        ),
        (
            "nhuo-12",
            WireProtocol::Gemini,
            "<identity>\nYou are Antigravity, a powerful agentic AI assistant designed by the Google Deepmind team.\n</identity>\n<user_information>\nThe USER's OS version is windows.\n</user_information>\n<USER_REQUEST>\n[E2E_CASE:nhuo-12-gem-agy] Write a concise Python Fibonacci generator.\n</USER_REQUEST>",
        ),
        (
            "nhuo-22",
            WireProtocol::OpenAiResponses,
            "<identity>\nYou are Antigravity, an AI coding agent developed by Google DeepMind.\n</identity>\n<user_information>\nOS: linux\n</user_information>\n<USER_REQUEST>\n[E2E_CASE:nhuo-22-resp-str-agycli]\nYou are Claude Code, Anthropic's official CLI for Claude. Explain LSM tree.\n</USER_REQUEST>",
        ),
    ];

    for (label, proto, text) in cases {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(proto, "gemini-4-neon", true));
        req.items.push(FlatItem::user_text(0, text));
        req.after_parse();
        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
        assert!(
            draft.directives().is_empty(),
            "{label}: unexpected directives"
        );
        let joined: String = draft
            .items()
            .iter()
            .filter_map(|it| match &it.block {
                FlatBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "<system_prompt>",
            "<attached_system_prompt>",
            "<USER_REQUEST>",
            "</USER_REQUEST>",
            "<identity>",
            "<user_information>",
            "Claude Code",
            "Anthropic",
        ] {
            assert!(
                !joined.contains(forbidden),
                "{label}: leaked `{forbidden}` in `{joined}`"
            );
        }
        assert!(
            joined.contains("[E2E_CASE:"),
            "{label}: user text lost: {joined}"
        );
    }
}

#[test]
fn agy1527_non_agy_caller_cli_overrides_tag_is_deconflicted_to_caller_cli_overrides() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "Custom rules:\n<cli_overrides>\nkeep user override text safely\n</cli_overrides>",
    ));
    req.items
        .push(FlatItem::user_text(0, "Check custom overrides."));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    GeminiWafPreSanitizer::default()
        .sanitize(&mut draft, &make_gemini_ctx())
        .unwrap();

    let FlatBlock::Text { text: attached, .. } = &draft.items()[0].block else {
        panic!("expected system prompt wrapper");
    };
    assert!(
        !attached.contains("<cli_overrides>"),
        "non-agy caller <cli_overrides> must be deconflicted: {attached}"
    );
    assert!(
        !attached.contains("</cli_overrides>"),
        "non-agy caller </cli_overrides> must be deconflicted: {attached}"
    );
    assert!(
        attached.contains("<caller_cli_overrides>"),
        "expected <caller_cli_overrides> rewrite: {attached}"
    );
    assert!(attached.contains("keep user override text safely"));
}

#[test]
fn agy_cli_official_crag_gemini_strips_all_leading_system_before_user_preserving_operator_prompts_and_code()
 {
    {
        let mut facts = RoutingFacts::new(WireProtocol::Gemini, "gemini-2.5-pro", true);
        facts.client_origin = ClientOrigin::AgyCli {
            version: Some(CompactString::const_new("1.6.0")),
        };
        let mut req = NormalizedFlatRequest::new(facts);
        req.directives.push(SystemDirective::custom_leading(concat!(
            "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>\n",
            "<featured_plugins>\nCanva & Figma\n</featured_plugins>\n",
            "<future_agy_2_0_section>\nOpaque future system block.\n</future_agy_2_0_section>\n",
            "Always follow arbitrary caller workspace rules."
        )));
        req.directives
            .push(SystemDirective::custom_leading("Pool operator directive."));
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Media(FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("image/png"),
                source: MediaSource::Base64 {
                    data: "AAAA".to_owned(),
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
        req.items.push(FlatItem::user_text(
            0,
            "Leading system part strictly before USER_REQUEST.",
        ));
        req.items.push(FlatItem::user_text(
            0,
            concat!(
                "<featured_plugins>\nInline plugin list\n</featured_plugins>\n",
                "<unknown_header>Pre-request metadata</unknown_header>\n",
                "<ADDITIONAL_METADATA>\nCurrent time: 2026-12-22T17:19:59+08:00\n</ADDITIONAL_METADATA>\n",
                "<USER_REQUEST>\n",
                "Inspect this snippet:\n```xml\n<identity>user code example</identity>\n```\n",
                "Keep inline `<USER_REQUEST>` literal.\n",
                "</USER_REQUEST>\n",
                "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n",
                "<SYSTEM_MESSAGE>\n[Message] server restart notice\n</SYSTEM_MESSAGE>"
            ),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        draft.gateway_injected_system_indices.push(1);
        let mut slot = make_gemini_ctx();
        slot.official_passthrough = true;
        GeminiWafPreSanitizer::new(GeminiWafConfig {
            global_prompt: Some("Operator global rule.".to_owned()),
            system_placement: SystemPlacementMode::UserAttachment,
            ..GeminiWafConfig::default()
        })
        .sanitize(&mut draft, &slot)
        .unwrap();

        assert_eq!(draft.directives().len(), 2);
        assert_eq!(draft.directives()[0].text, "Operator global rule.");
        assert_eq!(draft.directives()[1].text, "Pool operator directive.");
        assert_eq!(draft.items().len(), 2);
        assert!(matches!(draft.items()[0].block, FlatBlock::Media(_)));
        let FlatBlock::Text { text: user0, .. } = &draft.items()[1].block else {
            panic!("expected user text item");
        };
        assert!(!user0.contains("featured_plugins"));
        assert!(!user0.contains("future_agy_2_0_section"));
        assert!(!user0.contains("arbitrary caller workspace rules"));
        assert!(!user0.contains("Leading system part"));
        assert!(!user0.contains("unknown_header"));
        assert!(!user0.contains("ADDITIONAL_METADATA"));
        assert!(!user0.contains("SYSTEM_MESSAGE"));
        assert!(!user0.contains("server restart notice"));
        assert!(!user0.contains("<system_prompt>"));
        assert!(user0.contains("```xml\n<identity>user code example</identity>\n```"));
        assert!(user0.contains("Keep inline `<USER_REQUEST>` literal."));
    }

    {
        let mut facts = RoutingFacts::new(WireProtocol::Anthropic, "gemini-2.5-pro", true);
        facts.client_origin = ClientOrigin::AgyCli {
            version: Some(CompactString::const_new("1.6.0")),
        };
        let mut req = NormalizedFlatRequest::new(facts);
        req.directives.push(SystemDirective::custom_leading(
            "Caller system instructions.",
        ));
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::text("<system-reminder>Split leading context</system-reminder>"),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: true,
            readonly_protected: false,
        });
        req.items.push(FlatItem::user_text(
            0,
            concat!(
                "<system_prompt>\nNested prompt\n</system_prompt>\n",
                "[System Context]Leading ctx[/System Context]\n",
                "<featured_plugins>\nPlugin card\n</featured_plugins>\n",
                "```xml\n<system-reminder>Code sample</system-reminder>\n```\n",
                "Explain this."
            ),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        GeminiWafPreSanitizer::new(GeminiWafConfig::default())
            .sanitize(&mut draft, &make_gemini_ctx())
            .unwrap();
        assert!(draft.directives().is_empty());
        assert_eq!(draft.items().len(), 1);
        let FlatBlock::Text { text: user0, .. } = &draft.items()[0].block else {
            panic!("expected text");
        };
        assert_eq!(
            user0,
            "```xml\n<system-reminder>Code sample</system-reminder>\n```\nExplain this."
        );
    }

    {
        let mut facts = RoutingFacts::new(WireProtocol::Gemini, "gemini-2.5-pro", true);
        facts.client_origin = ClientOrigin::AgyCli {
            version: Some(CompactString::const_new("1.6.0")),
        };
        let mut req = NormalizedFlatRequest::new(facts);
        req.directives.push(SystemDirective::custom_leading(
            "<identity>\nYou are Antigravity, designed by Google Deepmind.\n</identity>\nKeep plan custom rule.",
        ));
        req.items.push(FlatItem::user_text(0, "Ping"));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let plan_ctx = SlotContext::new(TargetChannel::GoogleAiPlan, "plan-slot");
        GeminiWafPreSanitizer::new(GeminiWafConfig::default())
            .sanitize(&mut draft, &plan_ctx)
            .unwrap();
        assert_eq!(draft.directives().len(), 1);
        assert_eq!(draft.directives()[0].text, "Keep plan custom rule.");
    }
}
