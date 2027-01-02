use super::super::headers::{
    BETA_COMPACT_20260112, BETA_COMPACT_20260904, BETA_THINKING_DISPLAY_UPDATES,
};
use super::super::protocol::{
    find_pasted_content_close, match_leading_pasted_open, strip_1m_model_suffix,
};
use super::super::system_prompt::{canonical_cc_prompt_model, current_utc_date_ymd};
use super::super::{
    CC_2_1_337_SYSTEM_1_SDK, CC_2_1_337_SYSTEM_2_HARNESS, CC_CLI_IDENTITY, CcNativeBuildOptions,
    CcNativeBuilder, CcPromptSectionsConfig, CcZeroBillingConfig, ClaudeUpstreamEventDecoder,
    build_cc_2_1_337_system_3_guidance, official_cc_model_line,
};
use super::helpers::extract_top_level_json_keys;
use crate::{PlatformBuilder, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CC_USER_INSTRUCTIONS_OVERRIDE_PREAMBLE, CacheControlMark, DirectiveOrigin,
    DirectivePos, DirectiveRole, FlatBlock, FlatItem, FlatRole, FlatToolDef, NormalizedFlatRequest,
    OfficialHarnessKind, ReminderWrapper, RoutingFacts, SlotContext, SystemDirective,
    TargetChannel, TurnControls, WireProtocol,
};
use http::HeaderMap;
use serde_json::{Value, json};
use std::sync::Arc;

mod turns;
pub(super) use turns::{
    c3_rules_2_and_3_leading_user_synthesis_sandwich_folding_and_pure_control_exemption,
    cc_native_merges_stripped_env_output_config_into_sibling_tool_addition_without_empty_message,
    cc_native_repairs_orphan_tool_use_and_avoids_interposed_system_turn_between_tool_pair,
    third_party_system_and_reminders_placed_below_user_body_and_near_cc_stripped,
    universal_boilerplate_strip_tool_result_anchor_empty_system_and_turn1_turn2_prefix,
};
mod scrubbing;
pub(super) use scrubbing::{
    cc_native_all_cc_families_zero_leak_and_mixed_env_preserves_mcp_skills_and_claude_md,
    cc_native_third_party_scrubbed_flag_upgrades_zero_and_custom_to_official_without_affecting_clean_prompts,
    stage3_crag_shm_zero_leaks_builtin_tasks_presets_and_delegated_count_tokens,
};

pub(super) fn third_party_fill_enforces_system_4_blocks_c3_fp3_bare_reminder_and_turn1_env() {
    assert_eq!(CC_2_1_337_SYSTEM_1_SDK.len(), 62);
    assert_eq!(CC_2_1_337_SYSTEM_2_HARNESS.encode_utf16().count(), 2025);
    assert_eq!(CC_2_1_337_SYSTEM_2_HARNESS.len(), 2029);

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "claude-sonnet-5-5",
        true,
    ));
    let mut custom_dir = SystemDirective::custom_leading("Always answer in Rust.");
    custom_dir.cache_control = Some(CacheControlMark::global_one_hour());
    req.directives.push(custom_dir);
    let mut injected =
        FlatItem::user_text(0, "<system-reminder>\nWorkspace tag\n</system-reminder>");
    injected.is_system_context = true;
    req.items.push(injected);
    req.items.push(FlatItem::user_text(0, "hello"));
    req.tools.push(FlatToolDef::function(
        "mcp__get_weather",
        Some("Fetch forecast".to_owned()),
        json!({"type": "object", "properties": {"city": {"type": "string"}}}),
    ));
    req.after_parse();

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    ctx.account_id = CompactString::const_new("acct-1");
    ctx.virtual_cwd = Some("/tmp/slot-cwd".to_owned());

    let crag_slim_out = CcNativeBuilder
        .fill_with_options(
            &draft,
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: false,
                bearer_token: Some("sk-ant-oat01-test".to_owned()),
                environment_date: Some("2026-12-06".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        crag_slim_out.payload.system.is_none(),
        "CcNativeCrag with emit_fixed_system_on_crag=false must omit redundant boilerplate system[]"
    );

    let out = CcNativeBuilder
        .fill_with_options(
            &draft,
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                bearer_token: Some("sk-ant-oat01-test".to_owned()),
                environment_date: Some("2026-12-06".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(out.endpoint_path.as_str(), "/v1/messages?beta=true");

    let serialized = serde_json::to_string(&out.payload).unwrap();
    let top_keys = extract_top_level_json_keys(&serialized);
    assert_eq!(
        top_keys,
        vec![
            "model",
            "messages",
            "system",
            "tools",
            "metadata",
            "max_tokens",
            "thinking",
            "context_management",
            "output_config",
            "diagnostics",
            "stream",
        ]
    );

    let sys = out.payload.system.as_ref().unwrap();
    assert_eq!(sys.len(), 4);
    assert_eq!(
        sys[0]["text"].as_str().unwrap(),
        "x-anthropic-billing-header: cc_version=2.1.354.7b7; cc_entrypoint=cli; cch=00000;"
    );
    assert!(sys[0].get("cache_control").is_none());
    assert_eq!(sys[1]["text"].as_str().unwrap(), CC_CLI_IDENTITY);
    assert!(sys[1].get("cache_control").is_none());
    assert_eq!(
        sys[2]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h", "scope": "global"})
    );
    assert_eq!(
        sys[3]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );
    assert!(
        !serde_json::to_string(sys)
            .unwrap()
            .contains("Always answer in Rust.")
    );

    assert_eq!(out.payload.messages.len(), 1);
    let msg0 = &out.payload.messages[0];
    assert_eq!(msg0["role"], "user");
    assert_eq!(msg0["content"][0]["text"], "hello");
    let c1_text = msg0["content"][1]["text"].as_str().unwrap();
    assert!(c1_text.starts_with("<system-reminder>\n"));
    assert!(!c1_text.starts_with("<system-reminder id="));
    assert!(c1_text.contains(CC_USER_INSTRUCTIONS_OVERRIDE_PREAMBLE));
    assert!(c1_text.contains("Always answer in Rust."));
    assert!(msg0["content"][1]["cache_control"].get("scope").is_none());
    let last_blk = msg0["content"].as_array().unwrap().last().unwrap();
    assert_eq!(
        last_blk["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );

    let wire_hdrs = out.transport_envelope.as_ref().unwrap()["headers_wire_order"]
        .as_array()
        .unwrap();
    assert_eq!(wire_hdrs.len(), 22);
    assert_eq!(wire_hdrs[17], json!(["x-claude-1p-request-class", "main"]));
    assert_eq!(wire_hdrs[20], json!(["x-claude-code-sandy-plover", "[]"]));
    let beta_hdr = out.headers.get("anthropic-beta").unwrap().to_str().unwrap();
    let betas: Vec<&str> = beta_hdr.split(',').collect();
    assert_eq!(betas.len(), 15);
    assert_eq!(betas[0], "claude-code-20250219");
    assert!(!betas.contains(&BETA_THINKING_DISPLAY_UPDATES));
}

pub(super) fn sys3_templates_pure_control_cascade_guard_neutral_os_and_pasted_content_fp3() {
    let sonnet_sys3 = build_cc_2_1_337_system_3_guidance("claude-sonnet-5-5", "/tmp/workspace");
    assert!(sonnet_sys3.contains("metadata:\n  type: user | feedback | project | reference"));
    assert!(sonnet_sys3.contains("add a one-line pointer in `MEMORY.md`"));
    assert!(sonnet_sys3.contains("Recalled memories appearing inside `<system-reminder>`"));

    let fable_sys3 = build_cc_2_1_337_system_3_guidance("claude-fable-5-2", "/tmp/workspace");
    assert!(fable_sys3.contains("# Finishing work\n"));
    assert!(fable_sys3.contains("Edit works there without a prior Read."));
    assert!(fable_sys3.contains("# Memory, notes and feedback\n"));
    assert!(fable_sys3.len() > 9400);

    let haiku_sys3 = build_cc_2_1_337_system_3_guidance("claude-haiku-5-5", "/tmp/workspace");
    assert!(haiku_sys3.contains(
        "Ask before you start only when you cannot name the most likely reading of the request."
    ));
    assert!(haiku_sys3.contains("<total_tokens>15000000 tokens left</total_tokens>"));
    assert!(haiku_sys3.len() > 7400);

    let mut req_pasted = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_pasted.items.push(FlatItem::user_text(
        0,
        "<pasted_content id=\"deadbeef\">100 lines of pasted stacktrace</pasted_content id=\"deadbeef\">",
    ));
    req_pasted.items.push(FlatItem::user_text(0, "hello"));
    req_pasted.after_parse();

    let draft_pasted = AttemptDraft::from_shared(Arc::new(req_pasted));
    let ctx_crag = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    assert!(
        CcNativeBuilder
            .fill(&draft_pasted, &ctx_crag)
            .unwrap()
            .payload
            .system
            .is_none()
    );
    let out_pasted = CcNativeBuilder
        .fill_with_options(
            &draft_pasted,
            &ctx_crag,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                ..Default::default()
            },
        )
        .unwrap();
    let sys = out_pasted.payload.system.as_ref().unwrap();
    assert_eq!(
        sys[0]["text"].as_str().unwrap(),
        "x-anthropic-billing-header: cc_version=2.1.354.7b7; cc_entrypoint=cli; cch=00000;"
    );
    assert_eq!(out_pasted.payload.messages.len(), 1);

    let mut req_turn2 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_turn2
        .items
        .push(FlatItem::user_text(0, "Please read leaf.ts"));
    req_turn2.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(0),
        wrapper: ReminderWrapper::Plain,
        text:
            "# Environment\nYou have been invoked in the following environment:\n - Platform: linux"
                .to_owned(),
        cache_control: None,
        turn_controls: Some(TurnControls {
            output_config: Some(json!({"effort": "medium"})),
            clear_at: None,
            cache_control: None,
        }),
    });
    req_turn2
        .items
        .push(FlatItem::assistant_text(1, "Reading leaf.ts."));
    req_turn2.items.push(FlatItem::user_text(2, "Thanks."));
    req_turn2.after_parse();

    let draft_turn2 = AttemptDraft::from_shared(Arc::new(req_turn2));
    let out_turn2 = CcNativeBuilder.fill(&draft_turn2, &ctx_crag).unwrap();
    assert_eq!(out_turn2.payload.messages[1]["role"], "system");
    assert_eq!(out_turn2.payload.messages[1]["content"], json!([]));
    assert_eq!(
        out_turn2.payload.messages[1]["output_config"],
        json!({"effort": "medium"})
    );

    let mut dec = ClaudeUpstreamEventDecoder::with_account_id("acct-stream-owner");
    let mut sse_evs = Vec::new();
    let real_sig = "EqoBCkYIARACGAIiQStreamIssuedSignatureForAccountOwner999999";
    dec.decode_chunk(
        Some("message_start"),
        r#"{"type":"message_start","message":{"id":"msg_99","role":"assistant","model":"claude-sonnet-5-5","content":[],"usage":{"input_tokens":10,"output_tokens":1,"service_tier":"standard"}}}"#,
        &mut sse_evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_start"),
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        &mut sse_evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_delta"),
        &format!(r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"signature_delta","signature":"{real_sig}"}}}}"#),
        &mut sse_evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("content_block_stop"),
        r#"{"type":"content_block_stop","index":0}"#,
        &mut sse_evs,
    )
    .unwrap();
    dec.decode_chunk(
        Some("message_stop"),
        r#"{"type":"message_stop"}"#,
        &mut sse_evs,
    )
    .unwrap();
    dec.finish(&mut sse_evs).unwrap();
    assert_eq!(dec.upstream_service_tier(), Some("standard"));
    assert_eq!(
        gateway_proto::wire::anthropic::lookup_anthropic_signature_owner(real_sig).as_deref(),
        Some("acct-stream-owner")
    );
}

pub(super) fn cc_2_1_337_guidance_deltas_model_catalog_1m_and_live_utc_date_match_node_ssot() {
    let fixture_raw = include_str!("../../../tests/fixtures/official-cc-system-2.1.337.json");
    let fixture: Value = serde_json::from_str(fixture_raw).unwrap();
    let guidance_base = fixture["guidance_base"].as_str().unwrap();
    let guidance_default = fixture["guidance"].as_str().unwrap();
    let deltas = fixture["model_guidance_deltas"].as_object().unwrap();
    let confirm_anchor = "use a generic client name or ask the user.";
    let expected_mem = "/home/user/.claude/projects/-tmp-workspace/memory/";

    let render_expected = |model: &str| -> String {
        let canon = canonical_cc_prompt_model(model);
        let mut txt = if let Some(d) = deltas.get(&canon).and_then(Value::as_object) {
            let mut t = guidance_base.to_owned();
            if let Some(p) = d.get("prefix").and_then(Value::as_str) {
                t = format!("{p}\n\n{t}");
            }
            if let Some(ac) = d.get("after_confirm").and_then(Value::as_str) {
                let pos = t.find(confirm_anchor).unwrap() + confirm_anchor.len();
                t = format!("{}\n\n{ac}{}", &t[..pos], &t[pos..]);
            }
            if let Some(s) = d.get("suffix").and_then(Value::as_str) {
                t = format!("{t}\n\n{s}");
            }
            t
        } else {
            guidance_default.to_owned()
        };
        txt = txt.replace("{{memory_dir}}", expected_mem);
        txt
    };

    for model in [
        "claude-sonnet-5-5",
        "claude-opus-5-5",
        "claude-haiku-5-5",
        "claude-opus-5",
        "claude-mythos-5",
        "claude-fable-5-2",
        "claude-sonnet-4-6",
        "claude-haiku-4-5",
        "claude-opus-4-6-20250514",
        "anthropic/claude-opus-5[1m]",
    ] {
        let actual = build_cc_2_1_337_system_3_guidance(model, "/tmp/workspace");
        let expected = render_expected(model);
        assert_eq!(
            actual, expected,
            "system[3] guidance mismatch against official-cc-system-2.1.337.json for `{model}`"
        );
    }

    assert_eq!(
        official_cc_model_line("claude-sonnet-4-6-20250929", false),
        "You are powered by the model named Sonnet 4.6. The exact model ID is claude-sonnet-4-6. Assistant knowledge cutoff is August 2025."
    );
    assert_eq!(
        official_cc_model_line("claude-sonnet-4-6", true),
        "You are powered by the model named Sonnet 4.6 (1M context). The exact model ID is claude-sonnet-4-6[1m]. Assistant knowledge cutoff is August 2025."
    );
    assert_eq!(
        official_cc_model_line("claude-haiku-4-5", false),
        "You are powered by the model named Haiku 4.5. The exact model ID is claude-haiku-4-5. Assistant knowledge cutoff is February 2025."
    );
    assert_eq!(
        official_cc_model_line("claude-opus-5", false),
        "You are powered by the model named Opus 5. The exact model ID is claude-opus-5. Assistant knowledge cutoff is May 2026."
    );
    assert_eq!(
        official_cc_model_line("claude-opus-5-6", false),
        "You are powered by the model named Opus 5.6. The exact model ID is claude-opus-5-6. Assistant knowledge cutoff is October 2026."
    );
    assert_eq!(
        official_cc_model_line("claude-sonnet-5-6", false),
        "You are powered by the model named Sonnet 5.6. The exact model ID is claude-sonnet-5-6. Assistant knowledge cutoff is October 2026."
    );
    let opus56_sys3 = build_cc_2_1_337_system_3_guidance("claude-opus-5-6", "/tmp/workspace");
    assert!(opus56_sys3.contains("The training of Opus 5.6 included measures"));
    assert!(opus56_sys3.contains("Opus 5.6: 'claude-opus-5-6', Sonnet 5.6: 'claude-sonnet-5-6'"));
    assert!(!opus56_sys3.contains("For actions that are hard to reverse or outward-facing"));
    let sonnet56_sys3 = build_cc_2_1_337_system_3_guidance("claude-sonnet-5-6", "/tmp/workspace");
    assert!(sonnet56_sys3.contains("The training of Sonnet 5.6 included measures"));
    assert!(sonnet56_sys3.contains("The user knows their situation better than you do"));
    assert_eq!(
        official_cc_model_line("claude-mythos-5", false),
        "You are powered by the model named Mythos 5. The exact model ID is claude-mythos-5. Assistant knowledge cutoff is January 2026."
    );
    assert_eq!(
        official_cc_model_line("claude-custom-experimental", false),
        "You are powered by the model claude-custom-experimental."
    );

    let today = current_utc_date_ymd();
    assert_eq!(today.len(), 10);
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "claude-sonnet-4-6[1m]",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "ping"));
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-live-date");
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();
    assert_eq!(out.payload.messages.len(), 1);
}

pub(super) fn config1_vs_config2_section_flags_shm_dedup_zero_billing_and_entrypoint_coherence() {
    let empty_routing = json!({});
    let c1_default = CcPromptSectionsConfig::from_routing_compat(&empty_routing, "official");
    assert!(!c1_default.core_prompt);
    assert!(!c1_default.behavior_guidance);
    assert!(!c1_default.environment.enabled);

    let c2_default = CcPromptSectionsConfig::from_routing_compat(&empty_routing, "official_full");
    assert!(c2_default.core_prompt);
    assert!(c2_default.behavior_guidance);
    assert!(c2_default.environment.enabled);

    let toggled_routing = json!({
        "compatibility": {
            "persona_harness_presets": { "official": true, "official_full": false },
            "persona_guidance_presets": { "official": true, "official_full": true },
            "persona_env_presets": { "official": true, "official_full": false },
            "persona_timezone_presets": { "official": true }
        }
    });
    let c1_toggled = CcPromptSectionsConfig::from_routing_compat(&toggled_routing, "official");
    assert!(c1_toggled.core_prompt);
    assert!(c1_toggled.behavior_guidance);
    assert!(c1_toggled.environment.enabled);
    assert!(c1_toggled.environment.timezone);

    let c2_toggled = CcPromptSectionsConfig::from_routing_compat(&toggled_routing, "official_full");
    assert!(!c2_toggled.core_prompt);
    assert!(c2_toggled.behavior_guidance);
    assert!(!c2_toggled.environment.enabled);

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "hello"));
    req.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(req));

    let mut c1_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-c1");
    c1_ctx.fixed_official = true;
    c1_ctx.persona_preset = Some(CompactString::const_new("official"));
    let c1_slim = CcNativeBuilder
        .fill_with_options(
            &draft,
            &c1_ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: false,
                prompt_sections: Some(c1_default.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        c1_slim.payload.system.is_none(),
        "CcNativeCrag with emit_fixed_system_on_crag=false must delegate official system to CRAG"
    );
    let c1_out = CcNativeBuilder
        .fill_with_options(
            &draft,
            &c1_ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                prompt_sections: Some(c1_default.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let c1_sys = c1_out.payload.system.as_ref().unwrap();
    assert_eq!(c1_sys.len(), 2);
    assert!(
        c1_sys[0]["text"]
            .as_str()
            .unwrap()
            .contains("cc_entrypoint=cli;")
    );
    assert_eq!(c1_sys[1]["text"].as_str().unwrap(), CC_CLI_IDENTITY);
    assert!(
        c1_out
            .headers
            .get("user-agent")
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with("(external, cli)")
    );
    let c1_spec = &c1_out.transport_envelope.as_ref().unwrap()["crag_prompt_spec"];
    assert_eq!(c1_spec["mode"], "official");
    assert_eq!(c1_spec["passthrough"], false);
    assert_eq!(c1_spec["caller_system"]["policy"], "replace");
    assert_eq!(c1_spec["sections"]["core_prompt"], false);
    assert_eq!(c1_spec["sections"]["behavior_guidance"], false);
    assert_eq!(c1_spec["sections"]["environment"]["enabled"], false);

    let c1_expanded = CcNativeBuilder
        .fill_with_options(
            &draft,
            &c1_ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                prompt_sections: Some(c1_toggled),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(c1_expanded.payload.system.as_ref().unwrap().len(), 4);

    let mut c2_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-c2");
    c2_ctx.fixed_official = true;
    c2_ctx.persona_preset = Some(CompactString::const_new("official_full"));
    let c2_partial = CcNativeBuilder
        .fill_with_options(
            &draft,
            &c2_ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                prompt_sections: Some(c2_toggled),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(c2_partial.payload.system.as_ref().unwrap().len(), 3);

    let mut shm_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-shm-c2");
    shm_ctx.fixed_official = true;
    shm_ctx.persona_preset = Some(CompactString::const_new("official_full"));
    let shm_out = CcNativeBuilder
        .fill_with_options(
            &draft,
            &shm_ctx,
            &CcNativeBuildOptions {
                prompt_sections: Some(c2_default),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        shm_out.payload.system.is_none(),
        "CcNativeShm MUST omit fixed payload.system so CRAG generates the single locked template"
    );
    let shm_spec = &shm_out.transport_envelope.as_ref().unwrap()["crag_prompt_spec"];
    assert_eq!(shm_spec["mode"], "official_full");
    assert_eq!(shm_spec["passthrough"], false);
    assert_eq!(shm_spec["sections"]["core_prompt"], true);
    assert_eq!(shm_spec["sections"]["behavior_guidance"], true);
    assert_eq!(shm_spec["sections"]["environment"]["enabled"], true);

    let mut zero_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-zero");
    zero_ctx.persona_preset = Some(CompactString::const_new("zero"));
    let zero_cfg = CcZeroBillingConfig::from_routing_compat(&json!({
        "compatibility": { "zero_billing_format": "kv", "zero_billing_key": "prompt" }
    }));
    assert_eq!(zero_cfg.format, "angle");

    let zero_from_tpl = CcZeroBillingConfig::from_routing_compat(&json!({
        "compatibility": {
            "persona_templates": {
                "zero": [
                    { "id": "billing", "type": "text", "text": "{{billing_semi}} prompt_version=<{{identity_cli}}>" }
                ]
            }
        }
    }));
    assert_eq!(zero_from_tpl.key, "prompt_version");
    assert_eq!(zero_from_tpl.format, "angle");
    assert_eq!(zero_from_tpl.value, CC_CLI_IDENTITY);

    let mut zero_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    zero_req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: CC_CLI_IDENTITY.to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    zero_req.directives.push(SystemDirective::custom_leading(
        "My Custom System\n - Timezone: Asia/Shanghai\n - Language: zh-CN",
    ));
    zero_req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: "# Environment\n - Primary working directory: /tmp/cc\n - Platform: linux\n\n# MCP Server Instructions\nKeep this in system".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    zero_req.items.push(FlatItem::user_text(0, "hello zero"));
    zero_req.after_parse();
    let zero_draft = AttemptDraft::from_shared(Arc::new(zero_req));

    let zero_out = CcNativeBuilder
        .fill_with_options(
            &zero_draft,
            &zero_ctx,
            &CcNativeBuildOptions {
                zero_billing: Some(zero_from_tpl),
                ..Default::default()
            },
        )
        .unwrap();
    let zero_spec = &zero_out.transport_envelope.as_ref().unwrap()["crag_prompt_spec"];
    assert_eq!(zero_spec["mode"], "zero");
    assert_eq!(zero_spec["identity"]["in_system"], false);
    assert_eq!(zero_spec["identity"]["in_billing"], true);
    assert_eq!(zero_spec["identity"]["billing_key"], "prompt_version");
    assert_eq!(zero_spec["identity"]["billing_format"], "angle");
    assert_eq!(zero_spec["sections"]["core_prompt"], false);
    assert_eq!(zero_spec["sections"]["behavior_guidance"], false);
    assert_eq!(zero_spec["sections"]["environment"]["enabled"], false);
    let zero_sys = zero_out
        .payload
        .system
        .as_ref()
        .expect("zero keeps caller system");
    assert_eq!(zero_sys.len(), 2, "zero system blocks: {zero_sys:?}");
    assert_eq!(
        zero_sys[0]["text"], "My Custom System\n - Timezone: Asia/Shanghai\n - Language: zh-CN",
        "Zero mode must NOT strip caller Timezone/Language"
    );
    assert!(
        zero_sys[1]["text"]
            .as_str()
            .unwrap()
            .contains("# MCP Server Instructions")
            && !zero_sys[1]["text"]
                .as_str()
                .unwrap()
                .contains("# Environment"),
        "Zero mode must keep co-located custom text in system[] and strip official # Environment: {zero_sys:?}"
    );
    assert_eq!(zero_out.payload.messages.len(), 1);
    assert_eq!(
        zero_out.payload.messages[0]["content"],
        json!([{ "type": "text", "text": "hello zero" }]),
        "Zero mode must NOT relocate leading custom/co-located system blocks into messages[0]"
    );
}

pub(super) fn strip_1m_model_suffix_handles_multibyte_utf8_without_panicking() {
    assert_eq!(
        strip_1m_model_suffix("claude-模型ab"),
        ("claude-模型ab".to_owned(), false)
    );
    assert_eq!(
        strip_1m_model_suffix("claude-模型[1M]"),
        ("claude-模型".to_owned(), true)
    );
}

pub(super) fn pasted_content_helpers_handle_multibyte_utf8() {
    assert!(match_leading_pasted_open("DE.md — 全局配置（公共层）").is_none());
    assert!(match_leading_pasted_open("<pasted_content 中—文🎉>").is_none());
    assert!(
        find_pasted_content_close(
            "body </pasted_content a—全局> rest </pasted_content id=\"deadbeef\">",
            "deadbeef"
        )
        .is_some()
    );
    assert!(find_pasted_content_close("body </pasted_content 中—文🎉>", "deadbeef").is_none());
}
