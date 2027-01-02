use super::*;

#[test]
fn tools_track_scrubs_cli_identities_and_routing_json_switches_and_json_tool_output_work() {
    let routing_json = json!({
        "compatibility": {
            "craggemini_persona_preset": "official_full",
            "craggemini_inbound_system_mode": "keyword_replace",
            "craggemini_system_placement": "system_prompt_append",
            "craggemini_system_prompt": "Follow team guidelines.",
            "craggemini_prompt_normalization": "auto",
            "craggemini_system_prompt_rules": [
                {
                    "id": "kw1",
                    "enabled": true,
                    "match_type": "literal",
                    "pattern": "SECRET_CALLER_TOKEN",
                    "action": "replace",
                    "replacement": "REDACTED_CALLER_TOKEN",
                    "case_sensitive": true
                }
            ]
        },
        "gemini": {
            "waf_sanitizer": {
                "enabled": true,
                "strip_billing_headers": true,
                "strip_ctf_policy": "auto",
                "rewrite_agent_guidelines": true,
                "rewrite_codemode": true,
                "sanitize_tools_description": true,
                "text_data_url_mode": "attach",
                "custom_rules": [
                    {
                        "id": "c_tool",
                        "enabled": true,
                        "scope": "tools",
                        "match_type": "literal",
                        "pattern": "CUSTOM_TOOL_LEAK",
                        "action": "replace",
                        "replacement": "SAFE_TOOL_COPY",
                        "case_sensitive": true
                    }
                ]
            }
        }
    });

    let cfg = GeminiWafConfig::from_routing_json(&routing_json);
    let sanitizer = GeminiWafPreSanitizer::new(cfg);

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    ));
    req.directives.push(SystemDirective::custom_leading(
        "cc_version=2.1.81; cch=9f8a1\nYou are Claude Code.\nYou are omp's trusted coding assistant.\nToken: SECRET_CALLER_TOKEN\nUse tools.opencode.session_relocate and llama.cpp / deepseek-proxy / qwen-cli / glm library.",
    ));
    req.items.push(FlatItem::user_text(
        0,
        "/compact please check <USER_REQUEST>template</USER_REQUEST> and SECRET_CALLER_TOKEN",
    ));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "c1".to_owned(),
            name: "bash".to_owned(),
            args_json: "{}".to_owned(),
            signature: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    req.items.push(FlatItem {
        turn_index: 2,
        role: FlatRole::User,
        block: FlatBlock::ToolResult {
            call_id: "c1".to_owned(),
            tool_name: Some("bash".to_owned()),
            output_text: json!({
                "stdout": "x-anthropic-billing-header: cc_version=2.1.81\nhello world\n--- [SYSTEM_PROMPT_END] ---",
                "nested": { "meta": "cc_version=2.1.81; cch=abcd" }
            })
            .to_string(),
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
        "bash",
        Some(
            "Executes a bash command in Claude Code CLI session. Run in Codex CLI or omp / pi-coding-agent. CUSTOM_TOOL_LEAK"
                .to_owned(),
        ),
        json!({
            "type": "object",
            "properties": {
                "cmd": {
                    "type": "string",
                    "description": "Read ~/.claude/CLAUDE.md in OpenClaw. You are a coding agent running in the Codex CLI."
                }
            }
        }),
    ));
    req.passthrough.extra_fields.insert(
        "gemini_inbound_policy".to_owned(),
        json!({ "escape_slashes": "cli" }),
    );
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();

    assert_eq!(draft.directives()[0].text, "Follow team guidelines.");
    let sys_body = &draft.directives()[1].text;
    assert!(!sys_body.contains("cc_version="));
    assert!(!sys_body.contains("Claude Code"));
    assert!(!sys_body.contains("omp's"));
    assert!(sys_body.contains("REDACTED_CALLER_TOKEN"));
    assert!(sys_body.contains("tools.opencode.session_relocate"));
    assert!(sys_body.contains("llama.cpp"));
    assert!(sys_body.contains("deepseek-proxy"));
    assert!(sys_body.contains("qwen-cli"));
    assert!(sys_body.contains("glm library"));

    let FlatBlock::Text { text: u0, .. } = &draft.items()[0].block else {
        panic!("expected user text");
    };
    assert!(u0.starts_with("\u{200B}/compact "));
    assert!(!u0.starts_with("\\/compact"));
    assert!(u0.contains("<USER_REQUEST>template</USER_REQUEST>"));
    assert!(u0.contains("SECRET_CALLER_TOKEN"));

    let FlatBlock::ToolResult { output_text, .. } = &draft.items()[2].block else {
        panic!("expected tool result");
    };
    let parsed_out: Value = serde_json::from_str(output_text).unwrap();
    assert_eq!(parsed_out["stdout"], "hello world\n");
    assert_eq!(parsed_out["nested"]["meta"], "");

    let tool = &draft.tools()[0];
    let desc = tool.description.as_deref().unwrap();
    assert!(!desc.contains("Claude Code"));
    assert!(!desc.contains("Codex CLI"));
    assert!(!desc.contains("omp"));
    assert!(!desc.contains("pi-coding-agent"));
    assert!(!desc.contains("Antigravity"));
    assert!(desc.contains("SAFE_TOOL_COPY"));
    let cmd_desc = tool.input_schema["properties"]["cmd"]["description"]
        .as_str()
        .unwrap();
    assert!(!cmd_desc.contains("CLAUDE.md"));
    assert!(!cmd_desc.contains("OpenClaw"));
    assert!(!cmd_desc.contains("Codex CLI"));
    assert!(cmd_desc.contains("~/.agent/AGENTS.md"));
    assert!(cmd_desc.contains(GEMINI_NEUTRAL_IDENTITY));

    let mut req_off = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-2.5-pro",
        true,
    ));
    req_off.directives.push(SystemDirective::custom_leading(
        "You are Claude Code, Anthropic's official CLI for Claude.",
    ));
    req_off.items.push(FlatItem::user_text(0, "Hello"));
    req_off.after_parse();
    let mut draft_off = AttemptDraft::from_shared(Arc::new(req_off));
    let off_sanitizer = GeminiWafPreSanitizer::new(GeminiWafConfig::from_routing_json(&json!({
        "compatibility": { "craggemini_system_placement": "system_prompt_append" },
        "gemini": { "waf_sanitizer": { "enabled": false } }
    })));
    off_sanitizer
        .sanitize(&mut draft_off, &make_gemini_ctx())
        .unwrap();
    assert_eq!(
        draft_off.directives()[0].text,
        "You are Claude Code, Anthropic's official CLI for Claude."
    );
}

#[test]
fn gemini_waf_switch_purifies_stale_handles_and_maps_explicit_tool_ids_bijectively() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-3-pro",
        true,
    ));
    req.passthrough.prompt_cache_key = Some("pck_old".to_owned());
    req.passthrough.previous_response_id = Some("resp_old".to_owned());
    req.passthrough.extra_fields.insert(
        "cachedContent".to_owned(),
        Value::String("cachedContents/old".to_owned()),
    );
    req.passthrough.extra_fields.insert(
        "conversation_id".to_owned(),
        Value::String("cs_old".to_owned()),
    );
    req.passthrough
        .extra_fields
        .insert("thread".to_owned(), Value::String("thr_old".to_owned()));
    req.passthrough.extra_fields.insert(
        "_kinAccountId".to_owned(),
        Value::String("acct-old".to_owned()),
    );
    req.passthrough.extra_fields.insert(
        "request_id".to_owned(),
        Value::String("req_keep".to_owned()),
    );

    let explicit_id = "call_A1B2C3D4E5F6G7H8J9K0LMNO";
    let synthetic_id = "call_auto_1";
    req.items.push(FlatItem::user_text(0, "Run tool"));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: explicit_id.to_owned(),
            name: "read_file".to_owned(),
            args_json: r#"{"path":"x.rs"}"#.to_owned(),
            signature: None,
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
        block: FlatBlock::ToolCall {
            call_id: synthetic_id.to_owned(),
            name: "ls".to_owned(),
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
            call_id: explicit_id.to_owned(),
            tool_name: Some("read_file".to_owned()),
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

    let mut ctx = make_gemini_ctx();
    ctx.account_id = CompactString::const_new("acct-gem-b");
    ctx.slot_switched = true;
    ctx.session_purified = true;

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    GeminiWafPreSanitizer::default()
        .sanitize(&mut draft, &ctx)
        .unwrap();

    assert!(draft.passthrough().prompt_cache_key.is_none());
    assert!(draft.passthrough().previous_response_id.is_none());
    for removed in [
        "cachedContent",
        "conversation_id",
        "thread",
        "_kinAccountId",
    ] {
        assert!(
            !draft.passthrough().extra_fields.contains_key(removed),
            "stale key {removed} must be stripped on Gemini switch"
        );
    }
    assert_eq!(
        draft
            .passthrough()
            .extra_fields
            .get("request_id")
            .and_then(Value::as_str),
        Some("req_keep"),
        "gateway-injected request_id must be preserved"
    );
    assert_eq!(draft.id_map.tool_id_seed(), Some("gemini:acct-gem-b"));
    let mapped_explicit = draft
        .items()
        .iter()
        .find_map(|it| match &it.block {
            FlatBlock::ToolCall { call_id, name, .. } if name == "read_file" => {
                Some(call_id.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_ne!(mapped_explicit, explicit_id);
    assert_eq!(
        draft.id_map.to_client_tool_id(&mapped_explicit),
        explicit_id
    );
    let kept_synthetic = draft
        .items()
        .iter()
        .find_map(|it| match &it.block {
            FlatBlock::ToolCall { call_id, name, .. } if name == "ls" => Some(call_id.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        kept_synthetic, synthetic_id,
        "synthetic ID-less Gemini tool calls must never be permuted"
    );
}

#[test]
fn gemini_mcp_ext_tool_bridge_rewrites_hermes_and_third_party_tools_within_46b_and_64b_budgets() {
    let sanitizer = GeminiWafPreSanitizer::default();

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-4-neon",
        true,
    ));
    req.items
        .push(FlatItem::user_text(0, "Check past sessions."));
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::ToolCall {
            call_id: "call_1".to_owned(),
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
            call_id: "call_1".to_owned(),
            tool_name: Some("session_search".to_owned()),
            output_text: "found 2 sessions".to_owned(),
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
    let long_bare = "kubernetes_cluster_rollout_status_with_summary_and_diagnostics_v2";
    let tool_names = [
        "session_search",
        "memory",
        "terminal",
        "Bash",
        "mcp__foo",
        "my.tool:v1",
        "hermes_search",
        "mcp__hermes__exec",
        "mcp__openclaw__exec",
        "mcp__t3-code__run",
        "mcp__git__status",
        "mcp__ext__memory",
        long_bare,
    ];
    for name in tool_names {
        req.tools
            .push(FlatToolDef::function(name, None, json!({"type": "object"})));
    }
    req.tool_choice = ToolChoice::Tool {
        name: "session_search".to_owned(),
    };
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req.clone()));
    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();

    assert_eq!(
        draft.id_map.to_upstream_tool_name("session_search"),
        "mcp__ext__session_search"
    );
    assert_eq!(
        draft.id_map.to_client_tool_name("mcp__ext__session_search"),
        "session_search"
    );
    assert_eq!(
        draft.id_map.to_upstream_tool_name("terminal"),
        "mcp__ext__terminal"
    );
    assert_eq!(draft.id_map.to_upstream_tool_name("Bash"), "mcp__ext__Bash");
    assert_eq!(
        draft.id_map.to_upstream_tool_name("mcp__foo"),
        "mcp__ext__mcp_foo"
    );
    assert_eq!(
        draft.id_map.to_upstream_tool_name("my.tool:v1"),
        "mcp__ext__my_tool_v1"
    );
    assert_eq!(
        draft.id_map.to_upstream_tool_name("hermes_search"),
        "mcp__ext__agent_search"
    );
    assert_eq!(
        draft.id_map.to_upstream_tool_name("mcp__t3-code__run"),
        "mcp__ext__run"
    );
    assert_eq!(
        draft.id_map.to_upstream_tool_name("mcp__git__status"),
        "mcp__git__status"
    );

    assert_eq!(
        draft.id_map.to_upstream_tool_name("mcp__ext__memory"),
        "mcp__ext__memory"
    );
    let wire_memory = draft.id_map.to_upstream_tool_name("memory").to_owned();
    assert!(
        wire_memory.starts_with("mcp__ext__memory_") && wire_memory.len() <= 46,
        "unexpected wire name for bare memory: {wire_memory}"
    );
    assert_eq!(draft.id_map.to_client_tool_name(&wire_memory), "memory");
    assert_eq!(
        draft.id_map.to_client_tool_name("mcp__ext__memory"),
        "mcp__ext__memory"
    );

    let wire_hermes_exec = draft
        .id_map
        .to_upstream_tool_name("mcp__hermes__exec")
        .to_owned();
    let wire_openclaw_exec = draft
        .id_map
        .to_upstream_tool_name("mcp__openclaw__exec")
        .to_owned();
    assert_eq!(wire_hermes_exec, "mcp__ext__exec");
    assert!(
        wire_openclaw_exec.starts_with("mcp__ext__exec_") && wire_openclaw_exec.len() <= 46,
        "unexpected collision wire name: {wire_openclaw_exec}"
    );
    assert_ne!(wire_hermes_exec, wire_openclaw_exec);
    assert_eq!(
        draft.id_map.to_client_tool_name(&wire_hermes_exec),
        "mcp__hermes__exec"
    );
    assert_eq!(
        draft.id_map.to_client_tool_name(&wire_openclaw_exec),
        "mcp__openclaw__exec"
    );

    let wire_long = draft.id_map.to_upstream_tool_name(long_bare).to_owned();
    assert!(wire_long.starts_with("mcp__ext__"), "{wire_long}");
    assert!(wire_long.len() <= 46, "{wire_long} exceeded 46B");
    assert!(wire_long.contains("kubernetes_cluster"), "{wire_long}");
    assert_eq!(draft.id_map.to_client_tool_name(&wire_long), long_bare);

    sanitizer.sanitize(&mut draft, &make_gemini_ctx()).unwrap();
    assert_eq!(
        draft.id_map.to_upstream_tool_name("session_search"),
        "mcp__ext__session_search"
    );
    assert_eq!(draft.id_map.to_upstream_tool_name("memory"), wire_memory);
    assert_eq!(draft.id_map.to_upstream_tool_name(long_bare), wire_long);

    let cfg_off = GeminiWafConfig::from_routing_json(&json!({
        "compatibility": { "tool_name_rewrite": false }
    }));
    assert!(!cfg_off.tool_name_rewrite);
    let mut draft_off = AttemptDraft::from_shared(Arc::new(req.clone()));
    GeminiWafPreSanitizer::new(cfg_off)
        .sanitize(&mut draft_off, &make_gemini_ctx())
        .unwrap();
    assert_eq!(
        draft_off.id_map.to_upstream_tool_name("session_search"),
        "session_search"
    );
    assert_eq!(
        draft_off.id_map.to_upstream_tool_name("mcp__hermes__exec"),
        "mcp__agent__exec"
    );
    assert!(draft_off.id_map.to_upstream_tool_name(long_bare).len() <= 46);

    let mut g1_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "gemini-4-neon",
        true,
    ));
    g1_req.directives.push(SystemDirective::custom_leading(
        concat!(
            "You are Hermes Agent created by Nous Research, running inside OpenClaw and CodeBuddy / Trae / 通义灵码 / deepseek-harness.\n",
            "Follow Trae, CodeBuddy, T3 Code, t3-code, and t3_code workspace rules; keep extrae, trae_var, my_t3_code, and `Trae` untouched.\n",
            "```js\nconst keep = 'CodeBuddy / Trae / T3 Code / 通义灵码';\n```"
        ),
    ));
    g1_req.tools.push(FlatToolDef::function(
        "terminal",
        Some("CodeBuddy / Trae / 通义灵码 shell runner (keep `通义灵码` in code).".to_owned()),
        json!({"type": "object"}),
    ));
    g1_req.tools.push(FlatToolDef::function(
        "mcp__t3-code__apply",
        Some("T3 Code / t3-code / t3_code MCP patch applier.".to_owned()),
        json!({"type": "object"}),
    ));
    g1_req.tools.push(FlatToolDef::function(
        long_bare,
        Some("Overlong tool name from Hermes.".to_owned()),
        json!({"type": "object"}),
    ));
    g1_req.items.push(FlatItem::user_text(0, "check status"));
    g1_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("Checking tools first.".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Gemini,
                None,
                "sig_mock_thought_001",
            )),
            sealed: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    g1_req.after_parse();

    let mut crag_g1_draft = AttemptDraft::from_shared(Arc::new(g1_req.clone()));
    sanitizer
        .sanitize(&mut crag_g1_draft, &make_gemini_ctx())
        .unwrap();
    let extract_sys = |d: &AttemptDraft| -> String {
        if let Some(dir) = d.directives().first() {
            return dir.text.clone();
        }
        d.items()
            .iter()
            .find_map(|it| match &it.block {
                FlatBlock::Text { text, .. } if text.contains("<system_prompt>") => {
                    Some(text.clone())
                }
                _ => None,
            })
            .expect("relocated system prompt text")
    };
    let crag_sys = extract_sys(&crag_g1_draft);
    for forbidden in [
        "CodeBuddy",
        "Trae",
        "T3 Code",
        "t3-code",
        "t3_code",
        "通义灵码",
        "deepseek-harness",
    ] {
        if forbidden == "t3_code" && crag_sys.contains("my_t3_code") {
            continue;
        }
        let outside_code = crag_sys.split("```js").next().unwrap_or("");
        let outside_inline = outside_code.replace("`Trae`", "");
        assert!(
            !outside_inline.contains(forbidden),
            "GeminiCrag system leaked {forbidden}: {crag_sys}"
        );
    }
    assert!(
        crag_sys.contains("extrae")
            && crag_sys.contains("trae_var")
            && crag_sys.contains("my_t3_code")
    );
    assert!(crag_sys.contains("`Trae`"));
    assert!(crag_sys.contains("const keep = 'CodeBuddy / Trae / T3 Code / 通义灵码';"));
    let term_desc = crag_g1_draft.tools()[0].description.as_deref().unwrap();
    assert!(!term_desc.replace("`通义灵码`", "").contains("CodeBuddy"));
    assert!(!term_desc.replace("`通义灵码`", "").contains("Trae"));
    assert!(!term_desc.replace("`通义灵码`", "").contains("通义灵码"));
    assert!(term_desc.contains("`通义灵码`"));
    let t3_desc = crag_g1_draft.tools()[1].description.as_deref().unwrap();
    assert!(
        !t3_desc.contains("T3 Code")
            && !t3_desc.contains("t3-code")
            && !t3_desc.contains("t3_code")
    );
    assert!(t3_desc.contains("Antigravity CLI"));
    let crag_sys_snap = crag_sys.clone();
    let term_desc_snap = term_desc.to_owned();
    let t3_desc_snap = t3_desc.to_owned();
    sanitizer
        .sanitize(&mut crag_g1_draft, &make_gemini_ctx())
        .unwrap();
    assert_eq!(extract_sys(&crag_g1_draft), crag_sys_snap);
    assert_eq!(
        crag_g1_draft.tools()[0].description.as_deref(),
        Some(term_desc_snap.as_str())
    );
    assert_eq!(
        crag_g1_draft.tools()[1].description.as_deref(),
        Some(t3_desc_snap.as_str())
    );

    let gap_cfg = GeminiWafConfig {
        system_placement: SystemPlacementMode::UserAttachment,
        preserve_thought_signatures: false,
        ..Default::default()
    };
    let gap_sanitizer = GeminiWafPreSanitizer::new(gap_cfg);
    let mut gap_draft = AttemptDraft::from_shared(Arc::new(g1_req));
    let gap_ctx = SlotContext::new(TargetChannel::GoogleAiPlan, "gap-slot");
    gap_sanitizer.sanitize(&mut gap_draft, &gap_ctx).unwrap();
    assert!(
        gap_draft
            .directives()
            .iter()
            .any(|d| d.position == DirectivePos::Leading),
        "GoogleAiPlan must keep leading system_instruction instead of relocating to UserAttachment"
    );
    let gap_sys = &gap_draft.directives()[0].text;
    let gap_sys_outside_code = gap_sys
        .split("```js")
        .next()
        .unwrap_or("")
        .replace("`Trae`", "");
    for forbidden in [
        "Hermes",
        "Nous Research",
        "OpenClaw",
        "CodeBuddy",
        "Trae",
        "T3 Code",
        "通义灵码",
        "deepseek-harness",
    ] {
        assert!(
            !gap_sys_outside_code.contains(forbidden),
            "GoogleAiPlan system leaked {forbidden}: {gap_sys}"
        );
    }
    assert!(gap_draft.preserve_thinking_signatures);
    assert!(
        matches!(
            &gap_draft.items()[1].block,
            FlatBlock::Thinking { signature: Some(sig), .. } if sig.raw_signature == "sig_mock_thought_001"
        ),
        "GoogleAiPlan must preserve thought.signature"
    );
    let gap_long = gap_draft.id_map.to_upstream_tool_name(long_bare).to_owned();
    assert!(gap_long.starts_with("mcp__ext__") && gap_long.len() <= 64);
    assert!(
        gap_long.len() > 46,
        "GoogleAiPlan should use 64B budget: {gap_long}"
    );
    assert_eq!(gap_draft.id_map.to_client_tool_name(&gap_long), long_bare);

    let mut direct_draft = AttemptDraft::from_shared(Arc::new(req));
    let direct_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "direct");
    sanitizer.sanitize(&mut direct_draft, &direct_ctx).unwrap();
    assert_eq!(
        direct_draft.id_map.to_upstream_tool_name("session_search"),
        "session_search"
    );
    assert!(direct_draft.is_unmodified());
}
