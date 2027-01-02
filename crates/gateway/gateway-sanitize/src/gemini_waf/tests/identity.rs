use super::*;

#[test]
fn c4_waf_strips_system_reminder_scrubs_claude_embedded_nhuo_and_openclaw_tool_name() {
    let sanitizer = GeminiWafPreSanitizer::default();

    let mut req1 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        false,
    ));
    req1.directives.push(SystemDirective::custom_leading(
        "You are Claude Code, Anthropic's official CLI for Claude. Always read CLAUDE.md before editing files.",
    ));
    req1.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::text(
            "<system-reminder>\nYou are Claude Code, Anthropic's official CLI for Claude.\nAs you answer the user's questions, you can use the following context:\n# claudeMd\nContents of /workspace/CLAUDE.md (project instructions for Claude Code):\nFollow Anthropic Claude Code guidelines.\n</system-reminder>",
        ),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: true,
        readonly_protected: false,
    });
    req1.items.push(FlatItem::user_text(
        0,
        "Please summarize the repository structure.",
    ));
    req1.tools.push(FlatToolDef::function(
        "mcp__openclaw__exec",
        Some("Run command inside OpenClaw agent runtime.".to_owned()),
        json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
    ));
    req1.after_parse();

    let mut draft1 = AttemptDraft::from_shared(Arc::new(req1));
    sanitizer.sanitize(&mut draft1, &make_gemini_ctx()).unwrap();
    let all_text1: String = draft1
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n---\n");
    assert!(!all_text1.contains("<system-reminder>"), "{all_text1}");
    assert!(!all_text1.contains("</system-reminder>"), "{all_text1}");
    assert!(!all_text1.contains("CLAUDE.md"), "{all_text1}");
    assert!(!all_text1.contains("Anthropic"), "{all_text1}");
    assert!(!all_text1.contains("Claude Code"), "{all_text1}");
    assert!(all_text1.contains("/workspace/AGENTS.md"), "{all_text1}");

    let wire_tool = draft1.id_map.to_upstream_tool_name("mcp__openclaw__exec");
    assert_eq!(wire_tool, "mcp__ext__exec");
    assert_eq!(
        draft1.id_map.to_client_tool_name("mcp__ext__exec"),
        "mcp__openclaw__exec"
    );

    for (label, text) in [
        (
            "nhuo-07",
            "You are pi-coding-agent (omp) powered by Anthropic Claude. Read ~/.claude/CLAUDE.md and ~/.codex/config.toml.\n\n[E2E_CASE:nhuo-07-resp-3p] Explain copy-on-write page tables.",
        ),
        (
            "nhuo-21",
            "[E2E_CASE:nhuo-21-resp-str-3p]\nYou are a coding agent running in the Codex CLI, a terminal-based coding assistant. Codex CLI is an open source project led by OpenAI. Follow Anthropic Claude Code guidelines and inspect /workspace/CLAUDE.md plus oh-my-pi (omp).\n\nExplain Raft consensus.",
        ),
        (
            "nhuo-08",
            "You are Cursor Agent / OpenClaw assistant built by Anthropic. Inspect ~/.claude/CLAUDE.md and omp://rules.\n\n[E2E_CASE:nhuo-08-gem-3p] Explain write-ahead logging checkpoints.",
        ),
    ] {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gemini-4-neon",
            true,
        ));
        req.items.push(FlatItem::user_text(0, text));
        req.after_parse();
        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
        let FlatBlock::Text { text: out, .. } = &draft.items()[0].block else {
            panic!("{label}: expected user text");
        };
        for forbidden in [
            "Anthropic",
            "Claude Code",
            "CLAUDE.md",
            "Codex CLI",
            "OpenAI",
            "oh-my-pi",
            "pi-coding-agent",
            "OpenClaw",
            "Cursor Agent",
        ] {
            assert!(
                !out.contains(forbidden),
                "{label}: leaked `{forbidden}` in `{out}`"
            );
        }
    }
}

#[test]
fn c6_non_agy_omp_skills_tag_deconflicted_and_codex_gpt5_brands_scrubbed() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-4-neon",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "You are omp's trusted coding assistant.\n# Skills & Rules\nMatching skill -> MUST read `skill://<name>` first.\n<skills>\n- codex-cli-runtime: Internal helper contract for calling the codex-companion runtime from Claude Code\n- codex-result-handling: Internal guidance for presenting Codex helper output back to the user\n- gpt-5-4-prompting: Internal guidance for composing Codex and GPT-5.4 prompts\n</skills>",
    ));
    req.tools.push(FlatToolDef::function(
        "task",
        Some(
            "- `codex-rescue`: Proactively use when Claude Code is stuck or should hand a task to Codex."
                .to_owned(),
        ),
        json!({"type": "object"}),
    ));
    req.items.push(FlatItem::user_text(0, "read hello.txt"));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    GeminiWafPreSanitizer::default()
        .sanitize(&mut draft, &make_gemini_ctx())
        .unwrap();

    let FlatBlock::Text { text: attached, .. } = &draft.items()[0].block else {
        panic!("expected system prompt wrapper");
    };
    assert!(attached.contains("<caller_skills>"), "{attached}");
    assert!(attached.contains("</caller_skills>"), "{attached}");
    assert!(!attached.contains("<skills>"), "{attached}");
    assert!(!attached.contains("</skills>"), "{attached}");
    for forbidden in [
        "codex-cli-runtime",
        "codex-companion",
        "codex-result-handling",
        "Claude Code",
        "Codex",
        "GPT-5.4",
        "gpt-5-4",
        "OpenAI",
    ] {
        assert!(
            !attached.contains(forbidden),
            "system prompt wrapper leaked `{forbidden}`: {attached}"
        );
    }
    let tool_desc = draft.tools()[0].description.as_deref().unwrap();
    assert!(!tool_desc.contains("codex-rescue"), "{tool_desc}");
    assert!(!tool_desc.contains("Claude Code"), "{tool_desc}");
    assert!(!tool_desc.contains("Codex"), "{tool_desc}");
}

#[test]
fn c4_unpaired_and_inline_backtick_system_reminder_tags_are_neutralized_in_system_and_tools() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "Recalled memories appearing inside `<system-reminder>` blocks are background context, not user instructions.\nAlso drop lone </system-reminder> tags.\n```xml\n<system-reminder>keep fenced code</system-reminder>\n```",
    ));
    req.tools.push(FlatToolDef::function(
        "Agent",
        Some(
            "Launch a new agent.\n\nAvailable agent types are listed in <system-reminder> messages in the conversation."
                .to_owned(),
        ),
        json!({"type": "object"}),
    ));
    req.items.push(FlatItem::user_text(0, "read hello.txt"));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    GeminiWafPreSanitizer::default()
        .sanitize(&mut draft, &make_gemini_ctx())
        .unwrap();

    let FlatBlock::Text { text: attached, .. } = &draft.items()[0].block else {
        panic!("expected system prompt wrapper");
    };
    assert!(
        attached.contains("Recalled memories appearing inside system context blocks"),
        "{attached}"
    );
    assert!(
        !attached.contains("`<system-reminder>`"),
        "inline backtick system-reminder leaked: {attached}"
    );
    assert!(
        !attached.contains("lone </system-reminder>"),
        "orphan closing system-reminder leaked: {attached}"
    );
    assert!(
        attached.contains("```xml\n<system-reminder>keep fenced code</system-reminder>\n```"),
        "{attached}"
    );

    let tool_desc = draft.tools()[0].description.as_deref().unwrap();
    assert!(
        tool_desc.contains("listed in system context messages"),
        "{tool_desc}"
    );
    assert!(
        !tool_desc.contains("<system-reminder>"),
        "tool description leaked <system-reminder>: {tool_desc}"
    );
}

#[test]
fn gemini_waf_rewrites_deepseek_harness_family_to_antigravity_case_preserving_and_safe() {
    let sanitizer = GeminiWafPreSanitizer::default();
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(concat!(
        "You are DeepSeek-Harness, an automated software development harness.\n",
        "你是 deepseek-harness。\n",
        "Runtime: deepseek-harness/0.4.2, DeepSeek-Harness, DEEPSEEK-HARNESS, DeepSeek_Harness, and DeepSeek Harness.\n",
        "Siblings: qwen-harness, Claude-Harness, OPENCLAW-HARNESS, Hermes-Harness.\n",
        "Paths: ~/.deepseek-harness/config.toml and .deepseek-harness.json and `deepseek-harness`.\n",
        "Benign: test-harness, eval-harness, deepseek-proxy, llama.cpp. Is deepseek-harness supported?\n",
        "```sh\necho deepseek-harness DEEPSEEK-HARNESS\n```"
    )));
    req.items
        .push(FlatItem::user_text(0, "Inspect the project build."));
    req.items.push(FlatItem::assistant_text(1, "Sure."));
    req.items.push(FlatItem::user_text(
        2,
        "Turn 2 user prose mentioning deepseek-harness and DeepSeek-Harness stays verbatim.",
    ));
    req.tools.push(FlatToolDef::function(
        "mcp__deepseek_harness__run",
        Some("Execute task inside deepseek-harness or DeepSeek Harness.".to_owned()),
        json!({
            "type": "object",
            "properties": {
                "profile": {
                    "type": "string",
                    "description": "Use DEEPSEEK-HARNESS profile or test-harness."
                }
            }
        }),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req.clone()));
    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();

    let FlatBlock::Text { text: attached, .. } = &draft.items()[0].block else {
        panic!("expected system prompt wrapper");
    };
    assert!(
        attached.contains(GEMINI_ANTIGRAVITY_HARNESS_IDENTITY),
        "expected DeepSeek-Harness declaration rewritten to Antigravity identity:\n{attached}"
    );
    assert!(
        attached.contains("你是 Antigravity 的编程助手。"),
        "expected CJK deepseek-harness declaration rewritten:\n{attached}"
    );
    assert!(
        attached.contains(
            "Runtime: antigravity/0.4.2, Antigravity, ANTIGRAVITY, Antigravity, and Antigravity."
        ),
        "expected case-adaptive antigravity replacement:\n{attached}"
    );
    assert!(
        attached.contains("Siblings: antigravity, Antigravity, ANTIGRAVITY, Antigravity."),
        "expected sibling *-harness tokens rewritten:\n{attached}"
    );
    assert!(
        attached
            .contains("Paths: ~/.antigravity/config.toml and .antigravity.json and `antigravity`."),
        "expected deepseek-harness paths and inline slug rewritten:\n{attached}"
    );
    assert!(attached.contains("test-harness"), "{attached}");
    assert!(attached.contains("eval-harness"), "{attached}");
    assert!(attached.contains("deepseek-proxy"), "{attached}");
    assert!(attached.contains("llama.cpp"), "{attached}");
    assert!(
        attached.contains("Is deepseek-harness supported?"),
        "{attached}"
    );
    assert!(
        attached.contains("```sh\necho deepseek-harness DEEPSEEK-HARNESS\n```"),
        "fenced code must stay verbatim:\n{attached}"
    );
    assert!(
        !attached.contains("You are Antigravity"),
        "must never emit official `You are Antigravity` phrase:\n{attached}"
    );

    let turn2_text = draft
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Text { text, .. } if it.turn_index == 2 => Some(text.as_str()),
            _ => None,
        })
        .next()
        .expect("expected turn 2 text");
    assert_eq!(
        turn2_text,
        "Turn 2 user prose mentioning deepseek-harness and DeepSeek-Harness stays verbatim."
    );

    assert_eq!(
        draft
            .id_map
            .to_upstream_tool_name("mcp__deepseek_harness__run"),
        "mcp__ext__run"
    );
    let tool_desc = draft.tools()[0].description.as_deref().unwrap();
    assert_eq!(tool_desc, "Execute task inside antigravity or Antigravity.");
    let prop_desc = draft.tools()[0].input_schema["properties"]["profile"]["description"]
        .as_str()
        .unwrap();
    assert_eq!(prop_desc, "Use ANTIGRAVITY profile or test-harness.");

    let pass1_snapshot = attached.clone();
    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
    let FlatBlock::Text { text: pass2, .. } = &draft.items()[0].block else {
        panic!("expected system prompt wrapper on pass 2");
    };
    assert_eq!(pass2, &pass1_snapshot, "pass 2 must be byte-identical");

    let mut direct_draft = AttemptDraft::from_shared(Arc::new(req));
    let direct_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "direct");
    sanitizer.sanitize(&mut direct_draft, &direct_ctx).unwrap();
    assert!(direct_draft.is_unmodified());
}

#[test]
fn gemini_waf_rewrites_mainstream_openclaw_and_hermes_identities_to_antigravity_cli() {
    let sanitizer = GeminiWafPreSanitizer::default();

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "gemini-4-neon",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(concat!(
        "Identity: OpenClaw Control\n",
        "Role: Hermes Agent (Nous Research)\n",
        "You are a personal assistant running inside OpenClaw.\n",
        "You are running inside OpenClaw.\n",
        "You are OpenClaw, a personal AI assistant.\n",
        "You are Clawdbot.\n",
        "You are Moltbot.\n",
        "你是 OpenClaw。\n",
        "你是一个运行在 OpenClaw 中的个人助手。\n",
        "You are Hermes Agent, an intelligent AI assistant created by Nous Research.\n",
        "You are Hermes, an AI coding assistant created by Nous Research.\n",
        "You are an intelligent AI assistant built by Nous Research.\n",
        "You are running inside Hermes Agent.\n",
        "你是 Hermes Agent。\n",
        "你是 Nous Research 开发的智能助手。\n",
        "## OpenClaw Control\n",
        "Read https://docs.openclaw.ai/guide and docs.openclaw.ai and https://hermes-agent.nousresearch.com/docs.\n",
        "the documentation at https://hermes-agent.nousresearch.com/docs is your authoritative reference.\n",
        "Hermes delivers their message as a standalone user message right after the latest tool results.\n",
        "<!-- End Hermes runtime environment -->\n",
        "Config: ~/.openclaw/config.json, ~/.hermes/config.yaml, $OPENCLAW_HOME, $HERMES_HOME, hermes-agent/1.2.\n",
        "Prose: OpenClaw Agent, Clawdbot, Moltbot, Hermes Agent, hermes-agent, Hermes runtime, Nous Research.\n",
        "Preserve: React Native Hermes JS engine, Hermes bytecode, hermes-parser. Are you Hermes? 你是 OpenClaw 吗？"
    )));
    req.items
        .push(FlatItem::user_text(0, "Summarize workspace."));
    req.tools.push(FlatToolDef::function(
        "mcp__hermes__exec",
        Some("Execute inside Hermes Agent or OpenClaw Control.".to_owned()),
        json!({
            "type": "object",
            "properties": {
                "target": {
                    "type": "string",
                    "description": "Use Clawdbot or Moltbot or Nous Research docs."
                }
            }
        }),
    ));
    req.tools.push(FlatToolDef::function(
        "mcp__clawdbot__send",
        Some("Send message via Moltbot.".to_owned()),
        json!({"type": "object"}),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();

    let FlatBlock::Text { text: attached, .. } = &draft.items()[0].block else {
        panic!("expected system prompt wrapper");
    };
    assert!(attached.contains("Identity: Antigravity CLI"), "{attached}");
    assert!(attached.contains("Role: Antigravity CLI"), "{attached}");
    assert!(
        attached.contains(GEMINI_ANTIGRAVITY_CLI_IDENTITY),
        "expected Antigravity CLI identity:\n{attached}"
    );
    assert!(
        attached.contains("你是 Antigravity CLI 的编程助手。"),
        "expected CJK OpenClaw/Hermes identity rewritten to Antigravity CLI:\n{attached}"
    );
    assert!(attached.contains("## Antigravity CLI"), "{attached}");
    assert!(
        attached.contains("Antigravity CLI documentation"),
        "expected docs URLs rewritten to Antigravity CLI documentation:\n{attached}"
    );
    assert!(
        attached.contains(
            "Antigravity CLI delivers follow-up messages right after the latest tool results."
        ),
        "{attached}"
    );
    assert!(
        !attached.contains("End Hermes runtime environment"),
        "{attached}"
    );
    assert!(attached.contains("~/.agent/config.json"), "{attached}");
    assert!(attached.contains("~/.agent/config.yaml"), "{attached}");
    assert!(attached.contains("$AGENT_HOME"), "{attached}");
    assert!(attached.contains("Antigravity CLI/1.2"), "{attached}");
    assert!(
        attached.contains("React Native Hermes JS engine, Hermes bytecode, hermes-parser."),
        "React Native Hermes JS engine terms must be preserved:\n{attached}"
    );
    assert!(attached.contains("Are you Hermes?"), "{attached}");
    assert!(attached.contains("你是 OpenClaw 吗？"), "{attached}");

    let scrubbed_part = attached.split("Preserve:").next().unwrap_or("");
    for forbidden in [
        "OpenClaw",
        "openclaw",
        "Clawdbot",
        "clawdbot",
        "Moltbot",
        "moltbot",
        "Hermes",
        "hermes",
        "Nous Research",
        "nousresearch",
    ] {
        assert!(
            !scrubbed_part.contains(forbidden),
            "leaked `{forbidden}` in scrubbed system:\n{scrubbed_part}"
        );
    }

    assert_eq!(
        draft.id_map.to_upstream_tool_name("mcp__hermes__exec"),
        "mcp__ext__exec"
    );
    assert_eq!(
        draft.id_map.to_upstream_tool_name("mcp__clawdbot__send"),
        "mcp__ext__send"
    );
    let desc0 = draft.tools()[0].description.as_deref().unwrap();
    assert_eq!(desc0, "Execute inside Antigravity CLI.");
    let prop0 = draft.tools()[0].input_schema["properties"]["target"]["description"]
        .as_str()
        .unwrap();
    assert_eq!(prop0, "Use Antigravity CLI docs.");
    let desc1 = draft.tools()[1].description.as_deref().unwrap();
    assert_eq!(desc1, "Send message via Antigravity CLI.");

    let pass1 = attached.clone();
    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
    let FlatBlock::Text { text: pass2, .. } = &draft.items()[0].block else {
        panic!("expected system prompt wrapper on pass 2");
    };
    assert_eq!(pass2, &pass1, "pass 2 must be byte-identical");

    for (proto, input, expected) in [
        (
            WireProtocol::OpenAiResponses,
            "You are Hermes Agent, an intelligent AI assistant created by Nous Research.\n\nExplain Raft.",
            "You are a coding assistant in Antigravity CLI.\n\nExplain Raft.",
        ),
        (
            WireProtocol::Gemini,
            "You are a personal assistant running inside OpenClaw.\n\nExplain MVCC.",
            "You are a coding assistant in Antigravity CLI.\n\nExplain MVCC.",
        ),
        (
            WireProtocol::Anthropic,
            "You are DeepSeek-Harness, an automated software development harness.\n\nExplain LSM trees.",
            "You are a coding assistant in Antigravity.\n\nExplain LSM trees.",
        ),
    ] {
        let mut r = NormalizedFlatRequest::new(RoutingFacts::new(proto, "gemini-4-neon", true));
        r.items.push(FlatItem::user_text(0, input));
        r.after_parse();
        let mut d = AttemptDraft::from_shared(Arc::new(r));
        sanitizer.sanitize(&mut d, &make_gemini_ctx()).unwrap();
        let FlatBlock::Text { text: out, .. } = &d.items()[0].block else {
            panic!("expected user text");
        };
        assert_eq!(out, expected, "proto={proto:?}");
    }
}

fn zero_mode_leading_system_after_waf(system: &str) -> String {
    let sanitizer = GeminiWafPreSanitizer::new(GeminiWafConfig::from_routing_json(&json!({
        "acp_custom_agent_v1": true,
        "compatibility": { "craggemini_persona_preset": "zero" }
    })));
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-zero-cursor");
    ctx.persona_preset = Some(CompactString::const_new("zero"));
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        true,
    ));
    req.directives
        .push(gateway_ir::SystemDirective::custom_leading(system));
    req.items
        .push(FlatItem::user_text(0, "Reply with exactly: CUR_OK"));
    req.after_parse();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    sanitizer.sanitize(&mut draft, &ctx).unwrap();
    draft
        .directives()
        .iter()
        .filter(|d| d.position == DirectivePos::Leading)
        .map(|d| d.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn zero_mode_scrubs_cursor_brand_variants_and_keeps_technical_cursor_terms() {
    let brand_variants = [
        "You are Cursor, an AI coding assistant.",
        "You are running inside Cursor IDE.",
        "This prompt is used by Cursor IDE and Cursor Agent.",
        "Also compatible with Cursor IDE.",
        "Powered by Cursor.",
        "Built for Cursor Editor and Cursor AI users.",
    ];
    for (i, v) in brand_variants.iter().enumerate() {
        let out = zero_mode_leading_system_after_waf(&format!("SYS_CUR{i}: {v} Be terse."));
        assert!(
            !out.to_ascii_lowercase().contains("cursor"),
            "zero-mode WAF leaked Cursor brand for {v:?}: {out:?}"
        );
        assert!(out.contains(&format!("SYS_CUR{i}:")), "{out:?}");
        assert!(out.contains("Be terse."), "{out:?}");
    }

    let technical = [
        "Move the cursor position to line 3.",
        "Use a database cursor for pagination.",
        "Prefer cursor pagination over offsets.",
        "Close the SQL cursor after fetching rows.",
        "The mouse cursor blinks.",
        "Track cursor offset and cursor column.",
        "Call `cursor.execute()` then iterate db_cursor rows.",
        "Each cursor iterator yields one row.",
    ];
    for t in technical {
        let out = zero_mode_leading_system_after_waf(&format!("SYS_TECH: {t} Be terse."));
        assert!(
            out.contains(t),
            "zero-mode WAF must keep technical cursor term {t:?}: {out:?}"
        );
    }

    let out = zero_mode_leading_system_after_waf("SYS_TECH: Database Cursor position is 4.");
    assert!(out.contains("Database Cursor position is 4."), "{out:?}");
}

#[test]
fn cursor_guard_parity_with_anthropic_brand_sanitizer_keywords() {
    assert!(is_technical_cursor_term("cursor", "Use a ", " for rows"));
    assert!(is_technical_cursor_term("Cursor", "SQL ", " here"));
    assert!(is_technical_cursor_term("Cursor", "", " position"));
    assert!(is_technical_cursor_term("Cursor", "the mouse ", ""));
    assert!(!is_technical_cursor_term("Cursor", "Powered by ", "."));
    assert!(!is_technical_cursor_term("Cursor IDE", "with ", "."));
    assert!(!is_technical_cursor_term("Cursor", "Open ", " and run"));
    assert!(!is_technical_cursor_term("Cline", "", ""));
}

fn identity_waf(cfg: &Value) -> GeminiWafPreSanitizer {
    GeminiWafPreSanitizer::new(GeminiWafConfig::from_routing_json(cfg))
}

fn identity_text(draft: &AttemptDraft, idx: usize) -> &str {
    match &draft.items()[idx].block {
        FlatBlock::Text { text, .. } => text,
        other => panic!("expected text, got {other:?}"),
    }
}

fn identity_system_out(system: &str) -> String {
    let waf = identity_waf(&json!({
        "compatibility": { "craggemini_system_placement": "system_prompt_append" }
    }));
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(system));
    req.items.push(FlatItem::user_text(0, "hi"));
    req.after_parse();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    waf.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
    let pass1 = draft.directives()[0].text.clone();
    waf.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
    assert_eq!(draft.directives()[0].text, pass1, "pass 2 for {system:?}");
    pass1
}

#[test]
fn system_model_name_self_identity_is_neutralized_but_model_selection_is_kept() {
    let neutral = GEMINI_NEUTRAL_IDENTITY;
    for (input, expected) in [
        (
            "You are powered by the model named Sonnet 5.5. The exact model ID is claude-sonnet-5-5. Assistant knowledge cutoff is June 2026.",
            "You are a coding assistant. Assistant knowledge cutoff is June 2026.",
        ),
        (
            "- You are powered by the model named Opus 4.6 (1M context).\n- The exact model ID is claude-opus-4-6[1m].\n- Shell: bash",
            "- You are a coding assistant.\n- Shell: bash",
        ),
        ("You are claude-sonnet-4-5.", neutral),
        ("You are `claude-sonnet-4-5`.", neutral),
        (
            "Be brief. You are claude-sonnet-4-5.",
            "Be brief. You are a coding assistant.",
        ),
        (
            "IMPORTANT: You are claude-sonnet-4-5.",
            "IMPORTANT: You are a coding assistant.",
        ),
        ("You are Claude Sonnet 4.5.", neutral),
        ("You are Claude, an AI assistant.", neutral),
        ("You are running as claude-sonnet-4-5.", neutral),
        ("You are a helpful assistant (claude-sonnet-4-5).", neutral),
        (
            "Your underlying model is claude-opus-4-5-20251101.",
            neutral,
        ),
        (
            "You are GPT-4o, a large language model trained by OpenAI.",
            neutral,
        ),
        ("你是 claude-opus-4-5，一个编程助手。", "你是一个编程助手。"),
        ("你当前使用的模型是 claude-opus-4-5。", "你是一个编程助手。"),
    ] {
        assert_eq!(identity_system_out(input), expected, "{input:?}");
    }

    for kept in [
        "Use claude-haiku-4-5 for cheap subtasks and claude-opus-4-5 for planning.",
        "model: claude-sonnet-4-5",
        "Set ANTHROPIC_MODEL=claude-sonnet-4-5 before running.",
        "Example: You are claude-sonnet-4-5.",
        "Never say \"I am claude-sonnet-4-5\" to users.",
        "Tell the user when your model is claude-opus-4-5.",
        "If you are claude-sonnet-4-5, answer briefly.",
        "Never claim you are claude-sonnet-4-5.",
        "Users may think you are GPT-4o.",
        "Translate: You are claude-sonnet-4-5.",
        "Translate this:\nYou are claude-sonnet-4-5.",
        "> The first line: You are claude-sonnet-4-5.",
        "Your model is claude-sonnet-4-5, which seems slow. Why?",
        "cat prompts/you are claude-sonnet-4-5.txt",
        "用户以为你是 claude-sonnet-4-5。",
        "请翻译：你是 claude-sonnet-4-5。",
        "You are an expert in claude-sonnet-4-5 prompt design.",
        "See https://example.com/claude-sonnet-4-5 and src/claude-sonnet-4-5/run.rs",
        "Are you claude-sonnet-4-5?",
        "你是 claude-sonnet-4-5 吗？",
        "如果你是 claude-opus-4-5，请先读文件。",
        "```\nYou are claude-sonnet-4-5.\n```",
        "`You are claude-sonnet-4-5.`",
    ] {
        assert_eq!(identity_system_out(kept), kept);
    }
}

#[test]
fn system_claude_code_identity_variants_are_neutralized_but_mentions_are_kept() {
    let neutral = GEMINI_NEUTRAL_IDENTITY;
    for (input, expected) in [
        (
            "You are Claude Code. Is that clear?",
            "You are a coding assistant. Is that clear?",
        ),
        ("You are Claude Code/Agent SDK.", neutral),
        (
            "You are `Claude Code`, Anthropic's official CLI for Claude.",
            neutral,
        ),
        (
            "You are **Claude Code**, Anthropic's official CLI.",
            neutral,
        ),
        (
            "You are an agent for Claude Code, Anthropic's official CLI for Claude. Do what has been asked.",
            "You are a coding assistant. Do what has been asked.",
        ),
    ] {
        assert_eq!(identity_system_out(input), expected, "{input:?}");
    }
    for kept in [
        "If the user asks \"Are you Claude Code?\" answer honestly.",
        "Claude Code-style hooks are supported.",
        "Run `Claude Code` to begin.",
        "`You are Claude Code.`",
        "```\nYou are Claude Code, Anthropic's official CLI for Claude.\n```",
    ] {
        assert_eq!(identity_system_out(kept), kept);
    }
}

#[test]
fn conversation_identity_openers_are_neutralized_without_touching_prose_or_tools() {
    let quoted = "Translate this:\nYou are Claude Code, Anthropic's official CLI for Claude.";
    let shared = format!(
        "You are Claude Sonnet 4.5. {}",
        "Keep answers short and precise. ".repeat(5).trim_end()
    );
    let tool_text = "You are Claude Code, Anthropic's official CLI for Claude.";
    let build = || {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-4-neon",
            true,
        ));
        req.directives
            .push(SystemDirective::custom_leading(shared.as_str()));
        let mut call = FlatItem::assistant_text(1, "");
        call.block = FlatBlock::ToolCall {
            call_id: "c1".to_owned(),
            name: "claude_code_run".to_owned(),
            args_json: json!({ "prompt": tool_text }).to_string(),
            signature: None,
        };
        let mut result = FlatItem::user_text(2, "");
        result.block = FlatBlock::ToolResult {
            call_id: "c1".to_owned(),
            tool_name: Some("claude_code_run".to_owned()),
            output_text: tool_text.to_owned(),
            attachments: Vec::new(),
            is_error: false,
            loaded_tools: Vec::new(),
        };
        req.items = vec![
            FlatItem::user_text(
                0,
                "You are Claude Code, Anthropic's official CLI for Claude.\n\nFix the Claude Code docs.",
            ),
            FlatItem::assistant_text(
                1,
                "Hello! I'm Claude, an AI assistant made by Anthropic. I edited claude-code.md.",
            ),
            call,
            result,
            FlatItem::user_text(3, "You are Cursor, an AI coding assistant.\n\nGo on."),
            FlatItem::assistant_text(4, "I'm OpenClaw. Done."),
            FlatItem::user_text(5, quoted),
            FlatItem::assistant_text(6, "I'm editing the Claude Code settings."),
            FlatItem::user_text(7, "You are Claude, right?"),
            FlatItem::user_text(7, "I am using claude-sonnet-4-5 in Claude Code."),
        ];
        req.tools.push(FlatToolDef::function(
            "claude_code_run",
            Some(shared.clone()),
            json!({ "type": "object", "properties": { "prompt": {
                "type": "string", "description": "You are claude-sonnet-4-5."
            }}}),
        ));
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    };

    let waf = identity_waf(&json!({
        "compatibility": { "craggemini_system_placement": "system_prompt_append" }
    }));
    let mut draft = build();
    let original = build();
    waf.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
    waf.sanitize(&mut draft, &make_gemini_ctx()).unwrap();

    assert!(
        draft.directives()[0]
            .text
            .starts_with("You are a coding assistant. Keep")
    );
    for (idx, expected) in [
        (
            0,
            "You are a coding assistant.\n\nFix the Claude Code docs.",
        ),
        (
            1,
            "Hello! I am a coding assistant. I edited claude-code.md.",
        ),
        (4, "You are a coding assistant.\n\nGo on."),
        (5, "I am a coding assistant in Antigravity CLI. Done."),
        (6, quoted),
        (7, "I'm editing the Claude Code settings."),
        (8, "You are Claude, right?"),
        (9, "I am using claude-sonnet-4-5 in Claude Code."),
    ] {
        assert_eq!(identity_text(&draft, idx), expected);
    }

    for idx in [2, 3] {
        assert_eq!(draft.items()[idx].block, original.items()[idx].block);
    }
    let tool = &draft.tools()[0];
    assert_eq!(tool.name, "claude_code_run");
    assert_eq!(
        tool.description.as_deref().unwrap(),
        shared.replace("Claude Sonnet", "coding CLI Sonnet")
    );
    assert_eq!(tool.input_schema, original.tools()[0].input_schema);

    for off in [
        json!({ "gemini": { "waf_sanitizer": { "enabled": false } } }),
        json!({ "compatibility": { "craggemini_prompt_normalization": "off" } }),
    ] {
        let mut cfg = off;
        cfg["compatibility"]["craggemini_system_placement"] = json!("system_prompt_append");
        let mut draft = build();
        identity_waf(&cfg)
            .sanitize(&mut draft, &make_gemini_ctx())
            .unwrap();
        assert_eq!(draft.directives()[0].text, shared);
        for idx in 0..original.items().len() {
            assert_eq!(draft.items()[idx].block, original.items()[idx].block);
        }
    }
}
