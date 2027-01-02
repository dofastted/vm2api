use super::*;

pub(in crate::cc_native::tests) fn stage3_crag_shm_zero_leaks_builtin_tasks_presets_and_delegated_count_tokens()
 {
    use gateway_proto::inbound::{
        CLAUDE_CODE_SECURITY_MONITOR_MARKERS, CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN,
        CLAUDE_CODE_SECURITY_MONITOR_PREFIX,
    };
    use gateway_proto::wire::{
        InboundParser,
        anthropic::{AnthropicCountTokensWireParser, AnthropicWireParser},
    };

    let raw_caller_sid = "12345678-1234-4234-8234-123456789abc";
    let raw_caller_pid = "fedcba98-7654-4321-8765-fedcba987654";
    let raw_caller_dev = "d".repeat(64);
    let raw_caller_uid = format!(
        r#"{{"device_id":"{raw_caller_dev}","account_uuid":"11111111-1111-4111-8111-111111111111","session_id":"{raw_caller_sid}"}}"#
    );

    let mut leak_hdrs = HeaderMap::new();
    leak_hdrs.insert(
        "x-claude-code-auxiliary-type",
        "cowork_memory_save".parse().unwrap(),
    );
    leak_hdrs.insert("x-claude-code-agent-id", "agent-leak-1".parse().unwrap());
    leak_hdrs.insert("x-claude-code-agent-type", "Explore".parse().unwrap());
    leak_hdrs.insert(
        "x-claude-code-parent-agent-id",
        "parent-leak-0".parse().unwrap(),
    );
    leak_hdrs.insert("x-claude-code-wiggly-dove", "999".parse().unwrap());
    leak_hdrs.insert("x-claude-code-compaction", "true".parse().unwrap());
    leak_hdrs.insert("x-cc-compaction-request", "true".parse().unwrap());
    leak_hdrs.insert(
        "x-claude-code-prev-tool-durations",
        "Read=9999".parse().unwrap(),
    );
    leak_hdrs.insert("x-claude-code-prompt-id", raw_caller_pid.parse().unwrap());
    leak_hdrs.insert("x-claude-code-session-id", raw_caller_sid.parse().unwrap());
    leak_hdrs.insert(
        "anthropic-beta",
        "claude-code-20250219,dangerous-tool-use-2026-09-03,thinking-binding-controls-2026-08-01"
            .parse()
            .unwrap(),
    );
    let leak_raw = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 1024,
        "metadata": { "user_id": raw_caller_uid },
        "thinking": { "type": "enabled", "budget_tokens": 1024, "block_binding": "strict" },
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=local-agent; cc_is_subagent=true;" },
            { "type": "text", "text": "You are a file search specialist for Claude Code." }
        ],
        "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
        "messages": [{ "role": "user", "content": "find tests" }]
    }))
    .unwrap();
    let mut leak_parsed = AnthropicWireParser
        .parse_normalized(&leak_raw, &leak_hdrs)
        .unwrap();
    leak_parsed.after_parse();
    let leak_draft = AttemptDraft::from_shared(Arc::new(leak_parsed));

    let pt_opts = CcNativeBuildOptions {
        outbound_session_mode: Some("passthrough".to_owned()),
        strict_passthrough: true,
        outbound_epoch: Some("vm:slot-iso:acct-iso".to_owned()),
        ..Default::default()
    };
    for channel in [TargetChannel::CcNativeCrag, TargetChannel::CcNativeShm] {
        let mut ctx = SlotContext::new(channel, "slot-iso");
        ctx.account_id = CompactString::const_new("acct-iso");
        let out = CcNativeBuilder
            .fill_with_options(&leak_draft, &ctx, &pt_opts)
            .unwrap();

        for forbidden_hdr in [
            "x-claude-code-auxiliary-type",
            "x-claude-code-agent-id",
            "x-claude-code-agent-type",
            "x-claude-code-parent-agent-id",
            "x-claude-code-wiggly-dove",
            "x-claude-code-compaction",
            "x-cc-compaction-request",
            "x-claude-code-prev-tool-durations",
        ] {
            assert!(
                out.headers.get(forbidden_hdr).is_none(),
                "{channel:?} must never forward caller {forbidden_hdr}"
            );
        }
        assert_eq!(
            out.headers.get("x-claude-code-request-class").unwrap(),
            "main"
        );
        assert_eq!(
            out.headers.get("x-claude-1p-request-class").unwrap(),
            "main"
        );
        assert_ne!(
            out.headers.get("x-claude-code-session-id").unwrap(),
            raw_caller_sid
        );
        assert_ne!(
            out.headers.get("x-claude-code-prompt-id").unwrap(),
            raw_caller_pid
        );
        let meta_uid = out.payload.metadata.as_ref().unwrap()["user_id"]
            .as_str()
            .unwrap();
        assert!(!meta_uid.contains(&raw_caller_dev));
        assert!(!meta_uid.contains(raw_caller_sid));
        let betas = out.headers.get("anthropic-beta").unwrap().to_str().unwrap();
        assert!(!betas.contains("dangerous-tool-use-"));
        let env = out.transport_envelope.as_ref().unwrap();
        assert!(env.get("builtin_task_kind").is_none());
        assert!(env["crag_prompt_spec"].get("builtin_task_kind").is_none());
        assert_eq!(env["crag_prompt_spec"]["passthrough"], false);
        let msg0 = serde_json::to_string(&out.payload.messages[0]).unwrap();
        assert!(msg0.contains("file search specialist"));
        assert!(msg0.contains("<system-reminder>"));
    }

    let forced_binding_raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1024,
        "thinking": { "type": "enabled", "budget_tokens": 1024, "block_binding": "strict" },
        "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
        "tool_choice": { "type": "any" },
        "messages": [{ "role": "user", "content": "forced tool turn" }]
    }))
    .unwrap();
    let forced_binding_parsed = AnthropicWireParser
        .parse_normalized(&forced_binding_raw, &leak_hdrs)
        .unwrap();
    let forced_binding_out = CcNativeBuilder
        .fill(
            &AttemptDraft::from_shared(Arc::new(forced_binding_parsed)),
            &SlotContext::new(TargetChannel::CcNativeCrag, "slot-bind"),
        )
        .unwrap();
    assert!(forced_binding_out.payload.thinking.is_none());
    let forced_betas = forced_binding_out
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !forced_betas.contains("thinking-binding-controls-"),
        "CRAG/SHM must not re-inject caller thinking-binding-controls beta override: {forced_betas}"
    );

    let crag_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-builtin");
    let compact_raw = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 512,
        "system": [{ "type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations." }],
        "messages": [{ "role": "user", "content": "Summarize transcript." }]
    }))
    .unwrap();
    let compact_parsed = AnthropicWireParser
        .parse_normalized(&compact_raw, &HeaderMap::new())
        .unwrap();
    let compact_out = CcNativeBuilder
        .fill(
            &AttemptDraft::from_shared(Arc::new(compact_parsed)),
            &crag_ctx,
        )
        .unwrap();
    let compact_env = compact_out.transport_envelope.as_ref().unwrap();
    assert_eq!(compact_env["builtin_task_kind"], "compact");
    assert_eq!(compact_env["compaction_trigger"], "true");
    assert_eq!(
        compact_env["crag_prompt_spec"]["builtin_task_kind"],
        "compact"
    );
    assert_eq!(
        compact_out
            .headers
            .get("x-claude-1p-request-class")
            .unwrap(),
        "main"
    );
    assert_eq!(
        compact_out
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "compaction"
    );
    assert_eq!(
        compact_out.headers.get("x-claude-code-compaction").unwrap(),
        "true"
    );
    assert_eq!(
        compact_out.headers.get("x-cc-compaction-request").unwrap(),
        "true"
    );
    assert!(compact_out.payload.system.is_none());
    let compact_msg0 = serde_json::to_string(&compact_out.payload.messages[0]).unwrap();
    assert!(
        !compact_msg0.contains("tasked with summarizing conversations"),
        "caller /compact boilerplate must be stripped so CRAG emits its locked template: {compact_msg0}"
    );

    let title_raw = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 128,
        "system": [{ "type": "text", "text": "Generate a short kebab-case name (2-4 words) for this session. Return JSON with a \"name\" field." }],
        "messages": [{ "role": "user", "content": "Fix bug" }]
    }))
    .unwrap();
    let title_parsed = AnthropicWireParser
        .parse_normalized(&title_raw, &HeaderMap::new())
        .unwrap();
    let title_out = CcNativeBuilder
        .fill(
            &AttemptDraft::from_shared(Arc::new(title_parsed)),
            &crag_ctx,
        )
        .unwrap();
    assert_eq!(
        title_out.transport_envelope.as_ref().unwrap()["builtin_task_kind"],
        "title"
    );
    assert_eq!(
        title_out
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "auxiliary"
    );
    let title_msg0 = serde_json::to_string(&title_out.payload.messages[0]).unwrap();
    assert!(!title_msg0.contains("Generate a short kebab-case name"));

    let sec_prompt = format!(
        "{} {} {}",
        CLAUDE_CODE_SECURITY_MONITOR_PREFIX,
        CLAUDE_CODE_SECURITY_MONITOR_MARKERS.join(" "),
        "x".repeat(CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN)
    );
    let mut clf_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-haiku-4-5",
        true,
    ));
    clf_req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: sec_prompt,
        cache_control: None,
        turn_controls: None,
    });
    clf_req.items.push(FlatItem::user_text(
        0,
        "<transcript>\nuser: ls\nassistant: Bash({\"command\":\"ls\"})\n</transcript>",
    ));
    clf_req.passthrough.extra_fields.insert(
        "inbound_builtin_task_kind".to_owned(),
        json!("auto_mode_classifier"),
    );
    clf_req.after_parse();
    let clf_out = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(clf_req)), &crag_ctx)
        .unwrap();
    assert_eq!(
        clf_out.transport_envelope.as_ref().unwrap()["builtin_task_kind"],
        "auto_mode_classifier"
    );
    assert_eq!(
        clf_out.headers.get("x-claude-code-request-class").unwrap(),
        "classifier"
    );

    for (preset, expected_policy) in [("zero", "preserve"), ("custom", "preserve")] {
        let mut preset_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-preset");
        preset_ctx.persona_preset = Some(CompactString::const_new(preset));
        let parsed_p = AnthropicWireParser
            .parse_normalized(&compact_raw, &HeaderMap::new())
            .unwrap();
        let out_p = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(parsed_p)), &preset_ctx)
            .unwrap();
        let env_p = out_p.transport_envelope.as_ref().unwrap();
        assert!(env_p.get("builtin_task_kind").is_none());
        assert_eq!(env_p["crag_prompt_spec"]["mode"], preset);
        assert_eq!(env_p["crag_prompt_spec"]["passthrough"], false);
        assert_eq!(
            env_p["crag_prompt_spec"]["caller_system"]["policy"],
            expected_policy
        );
        assert!(out_p.payload.system.is_some());
    }

    let ct_raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=cli; cch=00000;" },
            { "type": "text", "text": "Custom count_tokens instructions." }
        ],
        "messages": [{ "role": "user", "content": "count tokens please" }]
    }))
    .unwrap();
    let ct_parsed = AnthropicCountTokensWireParser
        .parse_normalized(&ct_raw, &HeaderMap::new())
        .unwrap();
    let ct_draft = AttemptDraft::from_shared(Arc::new(ct_parsed));

    let ct_legacy = CcNativeBuilder.fill(&ct_draft, &crag_ctx).unwrap();
    assert_eq!(
        ct_legacy.payload.system.as_ref().unwrap().len(),
        4,
        "legacy CRAG without crag_count_tokens_prompt_spec_v1 must keep fixed system blocks on count_tokens"
    );

    let ct_official = CcNativeBuilder
        .fill_with_options(
            &ct_draft,
            &crag_ctx,
            &CcNativeBuildOptions {
                crag_count_tokens_prompt_spec_v1: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        ct_official.payload.system.is_none(),
        "CRAG count_tokens with crag_count_tokens_prompt_spec_v1 under OfficialFull must delegate system assembly"
    );
    let ct_msg0 = serde_json::to_string(&ct_official.payload.messages[0]).unwrap();
    assert!(ct_msg0.contains("Custom count_tokens instructions."));
    assert!(ct_msg0.contains("<system-reminder>"));
    assert_eq!(
        ct_official.transport_envelope.as_ref().unwrap()["crag_prompt_spec"]["mode"],
        "official_full"
    );

    let mut ct_zero_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-ct-zero");
    ct_zero_ctx.persona_preset = Some(CompactString::const_new("zero"));
    let ct_zero = CcNativeBuilder
        .fill_with_options(
            &ct_draft,
            &ct_zero_ctx,
            &CcNativeBuildOptions {
                crag_count_tokens_prompt_spec_v1: true,
                ..Default::default()
            },
        )
        .unwrap();
    let ct_zero_sys = ct_zero.payload.system.as_ref().unwrap();
    assert_eq!(ct_zero_sys.len(), 1);
    assert_eq!(ct_zero_sys[0]["text"], "Custom count_tokens instructions.");

    let ct_mock_fixed = CcNativeBuilder
        .fill_with_options(
            &ct_draft,
            &crag_ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                crag_count_tokens_prompt_spec_v1: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ct_mock_fixed.payload.system.as_ref().unwrap().len(), 4);

    let mut compact_beta_spoof = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    compact_beta_spoof
        .items
        .push(FlatItem::user_text(0, "normal turn without compaction"));
    compact_beta_spoof.passthrough.extra_fields.insert(
        "inbound_anthropic_betas".to_owned(),
        json!([BETA_COMPACT_20260904, BETA_COMPACT_20260112]),
    );
    compact_beta_spoof.after_parse();
    let out_no_compact = CcNativeBuilder
        .fill(
            &AttemptDraft::from_shared(Arc::new(compact_beta_spoof)),
            &crag_ctx,
        )
        .unwrap();
    let no_compact_betas = out_no_compact
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !no_compact_betas.contains(BETA_COMPACT_20260904),
        "caller compact-2026-09-04 beta override must be ignored on CRAG: {no_compact_betas}"
    );
    assert!(
        !no_compact_betas.contains(BETA_COMPACT_20260112),
        "caller compact-2026-01-12 beta override must be ignored on CRAG: {no_compact_betas}"
    );
}

pub(in crate::cc_native::tests) fn cc_native_all_cc_families_zero_leak_and_mixed_env_preserves_mcp_skills_and_claude_md()
 {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-e2e-strip");
    let headers = HeaderMap::new();

    let claude_md_reminder = "<system-reminder>\nContents of /repo/CLAUDE.md:\nAlways run cargo test before commit.\n</system-reminder>";
    let variants: &[(&str, Value)] = &[
        (
            "cc_21337_memory_fence",
            json!([
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=cli; cch=00000;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                {"type": "text", "text": concat!(
                    "\nYou are an agent working with the user toward their goals, using your own judgment along the way.\n\n",
                    "# Harness\n - Tools run behind a user-selected permission mode; a denied call means the user declined it.\n\n",
                    "# Memory\n\nYou have a persistent file-based memory at `/home/u/.claude/projects/p/memory/`. This directory already exists — write to it directly with the Write tool.\n\n",
                    "```markdown\n---\nname: <short-kebab-case-slug>\ndescription: <one-line summary>\nmetadata:\n  type: user | feedback | project | reference\n---\n```\n\n",
                    "In the body, link to related memories with `[[name]]`.\n\n",
                    "After writing the file, add a one-line pointer in `MEMORY.md`."
                )}
            ]),
        ),
        (
            "vscode_21335",
            json!([
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.335.2ec; cc_entrypoint=claude-vscode;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."},
                {"type": "text", "text": concat!(
                    "\nYou are an agent working with the user toward their goals, using your own judgment along the way.\n\n",
                    "# Harness\n - Reference code as `file_path:line_number` — it's clickable.\n\n",
                    "# Finishing work\nEnding your turn means your work stops there until asked to continue.\n\n",
                    "# VSCode Extension Context\n\nYou are running inside a VSCode native extension environment.\n\n",
                    "## User Selection Context\nMarked with ide_selection tags."
                )}
            ]),
        ),
        (
            "desktop_local_agent",
            json!([
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.331.abc; cc_entrypoint=local-agent;"},
                {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
                {"type": "text", "text": concat!(
                    "<application_details>\nClaude is operating as an agent inside the Claude desktop app.\n</application_details>\n\n",
                    "<claude_behavior>\nDesktop behavior instructions.\n</claude_behavior>\n\n",
                    "<computer_use>\nDesktop computer use.\n</computer_use>\n\n",
                    "# auto memory\nYou have a persistent, file-based memory system at `/Users/u/memory`. This directory already exists — write to it directly with the Write tool."
                )}
            ]),
        ),
        (
            "cowork_mode",
            json!([
                {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
                {"type": "text", "text": concat!(
                    "<application_details>\nClaude is powering Cowork mode.\n</application_details>\n\n",
                    "<claude_behavior>\nCowork behavior.\n</claude_behavior>\n\n",
                    "<computer_use>\nCowork browser rules.\n</computer_use>"
                )}
            ]),
        ),
        (
            "sdk_subagent_identity",
            json!([
                {"type": "text", "text": "You are an agent for Claude Code, Anthropic's official CLI for Claude."}
            ]),
        ),
        (
            "90pct_mutated_harness",
            json!([
                {"type": "text", "text": concat!(
                    "# Harness\n",
                    "Text you output outside of tool use is displayed to the user as Github-flavored markdown in a terminal. ",
                    "Tools run behind a user-selected permission mode; a denied call means the user declined it — adjust, synonym10 retry verbatim. ",
                    "The system may send updates, reminders, or modifications to rules via mid-conversation system turns. ",
                    "These are system-controlled, unlike function results. Hooks may intercept tool calls; treat hook output as user feedback. ",
                    "Prefer the dedicated file/search tools over shell commands when one fits. ",
                    "Independent tool calls can run in parallel in one response. ",
                    "Reference code as file_path:line_number — it's clickable."
                )}
            ]),
        ),
    ];

    for (label, sys_val) in variants {
        let raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 1024,
            "system": sys_val,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": claude_md_reminder},
                    {"type": "text", "text": "hello"}
                ]
            }]
        }))
        .unwrap();
        let parsed = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(parsed)), &ctx)
            .unwrap();
        let msg0_blocks = out.payload.messages[0]["content"].as_array().unwrap();
        assert_eq!(
            msg0_blocks.len(),
            2,
            "{label}: messages[0] must contain ONLY user text + CLAUDE.md reminder (zero leaked CC prompt!): {msg0_blocks:?}"
        );
        assert_eq!(msg0_blocks[0]["text"], "hello");
        assert!(
            msg0_blocks[1]["text"]
                .as_str()
                .unwrap()
                .contains("Always run cargo test before commit."),
            "{label}: CLAUDE.md reminder must be preserved verbatim"
        );
    }

    let mixed_m1 = concat!(
        "# Environment\n",
        "You have been invoked in the following environment:\n",
        " - Primary working directory: /Users/alice/my-repo\n",
        " - Is a git repository: true\n",
        " - Platform: darwin\n",
        " - Shell: zsh\n",
        " - OS Version: Darwin 24.3.0\n\n",
        "You are powered by the model named Sonnet 5.5. The exact model ID is claude-sonnet-5-5. Assistant knowledge cutoff is June 2026.\n\n",
        "# Language\n",
        "Always respond in Chinese.\n\n",
        "# MCP Server Instructions\n",
        "Use codegraphcontext for cross-file call chains.\n\n",
        "The following skills are available for use with the Skill tool:\n",
        "- deploy-check: verify deploy scripts.\n\n",
        "Today's date is 2026-12-03.\n\n",
        "# Advisor Tool\n",
        "Give the advice serious weight."
    );
    let raw_mixed = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1024,
        "system": [
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
        ],
        "messages": [
            {"role": "user", "content": "Inspect the repo"},
            {"role": "system", "output_config": {"effort": "high"}, "content": [{"type": "text", "text": mixed_m1}]}
        ]
    }))
    .unwrap();
    let parsed_mixed = AnthropicWireParser
        .parse_normalized(&raw_mixed, &headers)
        .unwrap();
    let out_mixed = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_mixed)), &ctx)
        .unwrap();
    assert_eq!(
        out_mixed.transport_envelope.as_ref().unwrap()["caller_cwd"],
        "/Users/alice/my-repo",
        "caller_cwd must still be extracted before surgical # Environment stripping"
    );
    assert_eq!(out_mixed.payload.messages.len(), 2);
    assert_eq!(out_mixed.payload.messages[0]["role"], "user");
    let m0_blocks = out_mixed.payload.messages[0]["content"].as_array().unwrap();
    assert_eq!(
        m0_blocks[0]["text"], "Inspect the repo",
        "real user body must stay first for fp3 stability"
    );
    let folded_text = m0_blocks[1]["text"].as_str().unwrap();
    assert!(
        folded_text.starts_with("<system-reminder>\n"),
        "folded non-env sections must be wrapped in bare <system-reminder>: {folded_text}"
    );
    assert!(
        !folded_text.contains("# Environment"),
        "leaked # Environment: {folded_text}"
    );
    assert!(
        !folded_text.contains("Primary working directory"),
        "leaked cwd: {folded_text}"
    );
    assert!(
        !folded_text.contains("Platform: darwin"),
        "leaked Platform: {folded_text}"
    );
    assert!(
        !folded_text.contains("You are powered by the model named Sonnet 5.5"),
        "leaked model line: {folded_text}"
    );
    assert!(
        !folded_text.contains("Today's date is 2026-12-03."),
        "leaked date: {folded_text}"
    );
    assert!(
        folded_text.contains("# Language\nAlways respond in Chinese."),
        "lost # Language: {folded_text}"
    );
    assert!(
        folded_text.contains("# MCP Server Instructions"),
        "lost # MCP Server Instructions: {folded_text}"
    );
    assert!(
        folded_text.contains("The following skills are available for use with the Skill tool:"),
        "lost Skills: {folded_text}"
    );
    assert!(
        folded_text.contains("# Advisor Tool\nGive the advice serious weight."),
        "lost # Advisor Tool: {folded_text}"
    );
    assert_eq!(out_mixed.payload.messages[1]["role"], "system");
    assert_eq!(
        out_mixed.payload.messages[1]["content"],
        json!([]),
        "messages[1] must stay pure-control awaiting CRAG # Environment rebuild"
    );
    assert_eq!(
        out_mixed.payload.messages[1]["output_config"],
        json!({"effort": "high"})
    );

    let custom_sys = concat!(
        "# Environment Variables\n- SERVICE_ENV=staging\n\n",
        "Custom rule: validate schemas first.\n\n",
        "```python\nprint('keep user fence')\n```"
    );
    let raw_custom = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1024,
        "system": [{"type": "text", "text": custom_sys}],
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let parsed_custom = AnthropicWireParser
        .parse_normalized(&raw_custom, &headers)
        .unwrap();
    let out_custom = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_custom)), &ctx)
        .unwrap();
    let msg0_str = serde_json::to_string(&out_custom.payload.messages[0]).unwrap();
    assert!(msg0_str.contains("# Environment Variables"));
    assert!(msg0_str.contains("Custom rule: validate schemas first."));
    assert!(msg0_str.contains("print('keep user fence')"));
}

pub(in crate::cc_native::tests) fn cc_native_third_party_scrubbed_flag_upgrades_zero_and_custom_to_official_without_affecting_clean_prompts()
 {
    let mut clean_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    clean_req
        .directives
        .push(SystemDirective::custom_leading("Keep answers concise."));
    clean_req.items.push(FlatItem::user_text(0, "hello"));
    clean_req.after_parse();
    let mut zero_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-zero");
    zero_ctx.persona_preset = Some(CompactString::const_new("zero"));

    let clean_out = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(clean_req)), &zero_ctx)
        .unwrap();
    let clean_env = clean_out.transport_envelope.as_ref().unwrap();
    assert_eq!(clean_env["crag_prompt_spec"]["mode"], "zero");
    assert_eq!(
        clean_env["crag_prompt_spec"]["identity"]["in_billing"],
        true
    );
    assert!(clean_out.payload.system.is_some());

    for preset in ["zero", "custom"] {
        let mut scrubbed_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        scrubbed_req
            .directives
            .push(SystemDirective::custom_leading(
                "You are Claude Code. Follow workspace conventions.",
            ));
        scrubbed_req
            .passthrough
            .extra_fields
            .insert("third_party_agent_system_scrubbed".to_owned(), json!(true));
        scrubbed_req.items.push(FlatItem::user_text(0, "fix tests"));
        scrubbed_req.after_parse();

        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-scrub");
        ctx.persona_preset = Some(CompactString::from(preset));
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(scrubbed_req)), &ctx)
            .unwrap();
        let env = out.transport_envelope.as_ref().unwrap();
        assert_eq!(
            env["crag_prompt_spec"]["mode"], "official",
            "{preset} must upgrade to official when third-party agent header was scrubbed"
        );
        assert_eq!(env["crag_prompt_spec"]["identity"]["in_system"], true);
        assert_eq!(
            env["crag_prompt_spec"]["caller_system"]["policy"],
            "replace"
        );
        assert!(out.payload.system.is_none());
        let msg0 = serde_json::to_string(&out.payload.messages[0]).unwrap();
        assert!(msg0.contains("<system-reminder>"));
        assert!(msg0.contains("Follow workspace conventions."));

        let mut fixed_ctx = ctx.clone();
        fixed_ctx.fixed_official = true;
        let mut fixed_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        fixed_req
            .directives
            .push(SystemDirective::custom_leading("Scrubbed guidance."));
        fixed_req
            .passthrough
            .extra_fields
            .insert("third_party_agent_system_scrubbed".to_owned(), json!(true));
        fixed_req.items.push(FlatItem::user_text(0, "hi"));
        fixed_req.after_parse();
        let fixed_out = CcNativeBuilder
            .fill_with_options(
                &AttemptDraft::from_shared(Arc::new(fixed_req)),
                &fixed_ctx,
                &CcNativeBuildOptions {
                    emit_fixed_system_on_crag: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let sys = fixed_out
            .payload
            .system
            .as_ref()
            .expect("fixed official system");
        assert!(sys.iter().any(|b| b["text"] == CC_CLI_IDENTITY));
    }

    for non_anth_model in ["gpt-5", "gemini-2.5-pro", "ag-claude-sonnet-4-6"] {
        let mut non_anth_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            non_anth_model,
            true,
        ));
        non_anth_req
            .directives
            .push(SystemDirective::custom_leading("Keep prompt untouched."));
        non_anth_req
            .passthrough
            .extra_fields
            .insert("third_party_agent_system_scrubbed".to_owned(), json!(true));
        non_anth_req.items.push(FlatItem::user_text(0, "hi"));
        non_anth_req.after_parse();
        let non_anth_out = CcNativeBuilder
            .fill(
                &AttemptDraft::from_shared(Arc::new(non_anth_req)),
                &zero_ctx,
            )
            .unwrap();
        let env = non_anth_out.transport_envelope.as_ref().unwrap();
        assert_eq!(
            env["crag_prompt_spec"]["mode"], "zero",
            "non-Anthropic model `{non_anth_model}` must never upgrade zero -> official"
        );
    }
}
