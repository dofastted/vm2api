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
    // Leading system-context block that MUST NOT pollute `fp3`!
    let mut injected =
        FlatItem::user_text(0, "<system-reminder>\nWorkspace tag\n</system-reminder>");
    injected.is_system_context = true;
    req.items.push(injected);
    // Real user prompt `"hello"` -> `2.1.337.946` in capture `selectors/sonnet.json:153`!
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

    // Real CRAG slot (`emit_fixed_system_on_crag: false`) omits redundant fixed `payload.system`;
    // `http_mock` (`emit_fixed_system_on_crag: true`) emits exact 11 wire keys including `system[0..3]`.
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

    // 1. Verify exact 11 top-level keys wire serialization order (at JSON object depth == 1)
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

    // 2. Verify `system[0..3]` fixed 4 blocks & C3 Rule 1 (`"hello"` -> `2.1.354.7b7`)
    //    with coherent interactive `cli` entrypoint (`CC_CLI_IDENTITY`).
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
    // Third-party custom prompt NEVER leaks into top-level `system[]`!
    assert!(
        !serde_json::to_string(sys)
            .unwrap()
            .contains("Always answer in Rust.")
    );

    // 3. Verify `messages[0]` puts real user body (`"hello"`) FIRST and places relocated bare
    //    `<system-reminder>` + `MHi` preamble BELOW user body with zero `scope:"global"` (#3084),
    //    and ZERO Turn-1-only synthetic `messages[1]` `# Environment` injection (preserves Turn 1 -> Turn 2 cache prefix!).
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

    // 5. Verify 22 application wire headers & 16 ordered interactive `cli` betas
    let wire_hdrs = out.transport_envelope.as_ref().unwrap()["headers_wire_order"]
        .as_array()
        .unwrap();
    assert_eq!(wire_hdrs.len(), 22);
    assert_eq!(wire_hdrs[17], json!(["x-claude-1p-request-class", "main"]));
    assert_eq!(wire_hdrs[20], json!(["x-claude-code-sandy-plover", "[]"]));
    let beta_hdr = out.headers.get("anthropic-beta").unwrap().to_str().unwrap();
    let betas: Vec<&str> = beta_hdr.split(',').collect();
    assert_eq!(betas.len(), 16);
    assert_eq!(betas[0], "claude-code-20250219");
    assert_eq!(betas[13], BETA_THINKING_DISPLAY_UPDATES);
}

pub(super) fn c3_rules_2_and_3_leading_user_synthesis_sandwich_folding_and_pure_control_exemption()
{
    // Missing leading user turn + mid-conversation `user -> system -> user` sandwich + pure control turn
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
    // Non-empty MidTurnContext sandwiched before another User -> MUST fold into `User A`!
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: DirectiveRole::Developer,
        position: DirectivePos::AfterItem(1),
        wrapper: ReminderWrapper::Plain,
        text: "Mid dynamic hint".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    // Pure control empty `role: "system"` sandwiched before `User B` -> C3 Rule 3 EXEMPT, stays `role: "system"`!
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
    // Trailing Assistant on `OpenAiResponses` (`last_is_turn == true`) -> anti-prefill guard!
    req.items
        .push(FlatItem::assistant_text(2, "Completed turn"));
    req.semantics.last_is_turn = true;

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();

    let msgs = &out.payload.messages;
    // C3 Rule 2: `messages[0]` synthesized as `role: "user"` (never `"system"` or `"assistant"`!)
    assert_eq!(msgs[0]["role"], "user");
    assert!(
        msgs[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Top rule")
    );
    assert_eq!(msgs[1]["role"], "assistant");

    // `Mid dynamic hint` folded into `User A` as bare `<system-reminder>` while pure control `role: "system"` stayed!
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

    // Anti-prefill guard appended trailing `user` continuation turn
    assert_eq!(msgs.last().unwrap()["role"], "user");
}

pub(super) fn sys3_templates_pure_control_cascade_guard_neutral_os_and_pasted_content_fp3() {
    // 1. Verify full `system[3]` templates (#69 #8): 5-paragraph `# Memory`, Fable 3 unique
    //    chapters (`# Finishing work`, `Edit` without prior `Read`, `# Memory, notes and feedback`),
    //    and Haiku trailing 3 paragraphs + `<total_tokens>15000000 tokens left</total_tokens>`.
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

    // 2. Verify pure `<pasted_content id="beef">` at `content[0]` does NOT pollute `fp3` (#69 #11)
    //    AND Turn 1 omits synthetic `messages[1]` `# Environment` (preserving Turn 1 -> Turn 2 cache prefix!):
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

    // 3. Verify `#74` cascade guard: when `OfficialEnvBlock` with `output_config` is stripped
    //    on Turn 2 (`!is_official_cc_inbound` or `CcNativeShm`), `messages[1]` preserves the
    //    pure output-control turn `{"role":"system","content":[],"output_config":{"effort":"medium"}}`!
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

    // 4. End-to-end decoder -> signature owner registry -> parser roundtrip (#69 #2):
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
    // 1. Exact byte-for-byte parity with `tests/fixtures/official-cc-system-2.1.337.json`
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

    // 2. Exact `MODEL_SENTENCE_CATALOG` cutoffs, `[1m]` tag, dated suffix stripping, and unknown fallback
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

    // 3. `current_utc_date_ymd()` produces live `YYYY-MM-DD`, and Turn 1 omits synthetic `messages[1]` `# Environment`
    //    (environment injection is governed uniformly by CRAG V6 `crag_prompt_spec.sections.environment`).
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
    // 1. Config 1 (`official`, 最简提示词) defaults to minimal (`core_prompt=false,
    //    behavior_guidance=false, environment.enabled=false`); Config 2 (`official_full`, 完整版)
    //    defaults to full 4-block CC 2.1.337 sections (`true, true, true`); Web toggles override cleanly.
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

    // 2. Config 1 (`official`) on `CcNativeCrag` emits CLI identity + `cc_entrypoint=cli` + `(external, cli)` UA
    //    and minimal 2-block `system[]` by default (opt-in toggles expand to 4 blocks).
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

    // Explicit opt-in expands Config 1 to full 4-block mode when configured via routing toggles.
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

    // Partial toggle on Config 2 (`core_prompt=false, behavior_guidance=true`) emits exact 3 blocks.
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

    // 3. `TargetChannel::CcNativeShm` emits `crag_prompt_spec` AND omits `payload.system` (zero 6-block dual prompt!).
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

    // 4. `Zero` mode emits valid `"angle"` / `"bare"` `billing_format`, NEVER `"kv"`,
    //    supports `persona_templates.zero` fallback (e.g. `prompt_version`), preserves caller system
    //    (including caller Timezone/Language & co-located custom rules from leading `# Environment`)
    //    directly in `payload.system` instead of `messages[0]`, and strips official CC boilerplate.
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

pub(super) fn universal_boilerplate_strip_tool_result_anchor_empty_system_and_turn1_turn2_prefix() {
    // 1. Spoofed-CC / non-official boilerplate NEVER leaks into `messages[0]` `<system-reminder>`,
    //    and empty custom system prompt emits ZERO bogus `<system-reminder>` tags!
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

    // 2. `tool_result` anchor protection: custom leading `<system-reminder>` MUST be placed
    //    AFTER leading `tool_result` blocks in `messages[0]`!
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

    // 2b. Paired `tool_result` following `assistant(tool_use)` remains `type: "tool_result"` at
    //     index 0 ahead of trailing user text blocks.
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

    // 3. Turn 1 -> Turn 2 cache prefix invariance: `system[]` and `messages[0]` are identical
    //    (ignoring rolling `cache_control` moved to Turn 2 tail) with ZERO Turn-1-only `# Environment`.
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

pub(super) fn strip_1m_model_suffix_handles_multibyte_utf8_without_panicking() {
    // `'型'` spans bytes 10..13 in `"claude-模型ab"` (len = 15 -> 15 - 4 = 11 mid-codepoint).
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

pub(super) fn third_party_system_and_reminders_placed_below_user_body_and_near_cc_stripped() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;
    use gateway_proto::wire::openai_chat::OpenAiChatWireParser;

    // 1. Anthropic wire: third-party system (mixing near-CC # Harness + CC identity + custom rule)
    //    plus an inbound leading `<system-reminder>` before the user's real question.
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
    // Real user body MUST come FIRST, BEFORE relocated system and inbound reminder!
    assert_eq!(m0_blocks[0]["text"], "Fix the parser bug.");
    let relocated_sys = m0_blocks[1]["text"].as_str().unwrap();
    assert!(relocated_sys.starts_with("<system-reminder>\n"));
    assert!(relocated_sys.contains("Always reply with concise bullet points"));
    assert!(!relocated_sys.contains("You are Claude Code"));
    assert!(!relocated_sys.contains("C2 frameworks"));
    let inbound_rem = m0_blocks[2]["text"].as_str().unwrap();
    assert!(inbound_rem.contains("Workspace branch: main"));

    // Turn 1 -> Turn 2 KV-cache prefix invariance on `messages[0]`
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

    // 2. OpenAI Chat wire: concatenated `<system-reminder>` ahead of user text + system role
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

    // 3. Issue #4195 (Diff A5): trailing `<total_tokens>` inside `role:"user"` carrying ONLY
    //    `cache_control` (after `tool_result`) is stripped and its breakpoint (with `ttl`)
    //    migrates losslessly back onto the preceding `tool_result` block.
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

pub(super) fn stage3_crag_shm_zero_leaks_builtin_tasks_presets_and_delegated_count_tokens() {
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

    // 1. Cut ALL caller header / subagent / session / metadata / beta override leaks on BOTH
    //    `CcNativeCrag` and `CcNativeShm`, even under `outbound_session_mode: "passthrough"`.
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
        // Custom subagent uses `builtin_task_kind: None` and relocates specialist prompt into `<system-reminder>`
        let env = out.transport_envelope.as_ref().unwrap();
        assert!(env.get("builtin_task_kind").is_none());
        assert!(env["crag_prompt_spec"].get("builtin_task_kind").is_none());
        assert_eq!(env["crag_prompt_spec"]["passthrough"], false);
        let msg0 = serde_json::to_string(&out.payload.messages[0]).unwrap();
        assert!(msg0.contains("file search specialist"));
        assert!(msg0.contains("<system-reminder>"));
    }

    // 1b. Caller `thinking-binding-controls-*` beta override MUST NOT re-inject the beta
    //     on CRAG/SHM when thinking is degraded (e.g., forced `tool_choice`).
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

    // 2. Pure built-in fixed tasks (`compact`, `title`, `auto_mode_classifier`):
    //    emit `builtin_task_kind` on envelope + `crag_prompt_spec`, strip caller boilerplate.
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

    // Verified `auto_mode_classifier` (via parsed `inbound_builtin_task_kind`)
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

    // 3. Explicit `zero` and `custom` presets remain explicit exceptions (`builtin_task_kind: None`,
    //    cleaned custom system blocks preserved in `payload.system`).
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

    // 4. Delegated CRAG `count_tokens` gated on `crag_count_tokens_prompt_spec_v1`:
    //    - When `crag_count_tokens_prompt_spec_v1 == true`: omits hardcoded 2.1.337
    //      `payload.system` under `Official`/`OfficialFull`, relocates custom rules into
    //      `<system-reminder>`, and attaches `prompt_spec` + `builtin_task_kind`.
    //    - When `crag_count_tokens_prompt_spec_v1 == false` (legacy pre-upgrade CRAG): keeps
    //      4 fixed `payload.system` blocks so old kernels never undercount `system`.
    //    - `Zero`/`Custom` keeps cleaned `system`, and `emit_fixed_system_on_crag: true`
    //      forces 4 fixed blocks even when the capability flag is set.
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

    // 4a. Legacy pre-upgrade CRAG (default `crag_count_tokens_prompt_spec_v1: false`) keeps 4 fixed system blocks.
    let ct_legacy = CcNativeBuilder.fill(&ct_draft, &crag_ctx).unwrap();
    assert_eq!(
        ct_legacy.payload.system.as_ref().unwrap().len(),
        4,
        "legacy CRAG without crag_count_tokens_prompt_spec_v1 must keep fixed system blocks on count_tokens"
    );

    // 4b. Upgraded CRAG (`crag_count_tokens_prompt_spec_v1: true`) delegates system assembly to CRAG.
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

    // 5. Caller `inbound_anthropic_betas` MUST NOT inject `compact-2026-09-04` or
    //    `compact-2026-01-12` on CRAG/SHM without matching `context_management.edits`!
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

pub(super) fn cc_native_merges_stripped_env_output_config_into_sibling_tool_addition_without_empty_message()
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

    // Cover all three orderings inside `messages[1]` (`role: "system"` + `output_config`):
    // 1) `[# Environment, tool_addition]` (real CC 2.1.348 mixed system turn shape)
    // 2) `[tool_addition, # Environment]` (reverse order)
    // 3) `[tool_addition]` only with `output_config`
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
        // Advisor tool's dotted model alias is normalized too.
        let wire_adv = &out.payload.tools.as_ref().unwrap()[0];
        assert_eq!(wire_adv["model"], "claude-opus-5-5");
    }
}

pub(super) fn cc_native_all_cc_families_zero_leak_and_mixed_env_preserves_mcp_skills_and_claude_md()
{
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-e2e-strip");
    let headers = HeaderMap::new();

    // 1. All CC family variants (CC 2.1.337 with # Memory fence, VSCode, Desktop local-agent,
    //    Cowork, Classic 2.1.x, Legacy 1.x, SDK subagent, 90%-similar mutated prompt) must leak
    //    0 bytes into `messages[0]` while keeping `CLAUDE.md` reminder and real user text intact.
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

    // 2. Mixed `messages[1]` `role: "system"` with `# Environment` + `# Language` +
    //    `# MCP Server Instructions` + Skills + `# Advisor Tool` + `output_config`:
    //    - `caller_cwd` is extracted before stripping
    //    - `# Environment` / model / date are stripped
    //    - MCP / Language / Skills / Advisor are folded into `messages[0]` `<system-reminder>`
    //      BELOW real user body (keeping `fp3` intact)
    //    - `messages[1]` becomes pure-control (`content: []` + `output_config`) so CRAG 6.0.39
    //      rebuilds the slot-aligned `# Environment` (with `caller_cwd`) in `messages[1]`!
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

    // 3. Negative safety guard: custom system prompt with user Python code fence & `# Environment Variables`
    //    must survive in `messages[0]` `<system-reminder>` verbatim.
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

pub(super) fn cc_native_third_party_scrubbed_flag_upgrades_zero_and_custom_to_official_without_affecting_clean_prompts()
 {
    // 1. Clean prompt under `zero` stays `zero` (billing-header identity, caller system preserved).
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

    // 2. When `AnthropicPreSanitizer` sets `third_party_agent_system_scrubbed = true`, both
    //    `zero` and `custom` upgrade to `official` (WAF-equivalent official Claude Code identity
    //    in `system[]`, scrubbed prompt relocated into `messages[0]` `<system-reminder>`).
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

        // With `fixed_official = true`, minimal official blocks are emitted directly in `system[]`.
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

    // 3. Non-Anthropic models (`gpt-5`, `gemini-2.5-pro`) must NEVER upgrade `zero` -> `official`
    //    even if `third_party_agent_system_scrubbed` is present on extra_fields.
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

pub(super) fn cc_native_repairs_orphan_tool_use_and_avoids_interposed_system_turn_between_tool_pair()
 {
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-orphan");

    // 1. Pure-control `role: "system"` between `assistant(tool_use)` and `user(tool_result)`
    //    must be deferred AFTER `user(tool_result)` so the tool pair stays adjacent!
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

    // 2. Orphan `tool_use` followed by plain user message (missing tool_result) AND orphan
    //    `tool_result` with unknown ID are both repaired cleanly.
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

    // 3. Trailing orphan `assistant(tool_use)` with thinking disabled gets a synthetic user turn.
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

    // 4. Assistant turn containing ONLY an empty-id `tool_use` block must not emit `content: []`.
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
    // Skip `after_parse()` (which auto-backfills blank `call_id`) so this exercises
    // `repair_outbound_anthropic_tool_pairs`'s defense-in-depth empty-id guard directly.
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
