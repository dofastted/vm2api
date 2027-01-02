use super::super::headers::{
    BETA_ADVANCED_TOOL_USE, BETA_COMPACT_20260112, BETA_COMPACT_20260904, BETA_CONTEXT_1M,
    BETA_EFFORT, BETA_EXTENDED_CACHE_TTL, BETA_FALLBACK_CREDIT, BETA_INTERLEAVED_THINKING,
    BETA_PER_TURN_CONTROL, BETA_SERVER_SIDE_FALLBACK, BETA_SERVER_SIDE_FALLBACK_DEFAULT,
    BETA_STRUCTURED_OUTPUTS, BETA_THINKING_BINDING, BETA_THINKING_DISPLAY_UPDATES,
    BETA_TOOL_PROVENANCE, HAIKU_4_5_11_BETAS,
};
use super::super::protocol::{
    resolve_cc_max_tokens, sanitize_turn_output_config, supports_adaptive_thinking,
};
use super::super::{
    CC_2_1_337_SYSTEM_2_HARNESS, CcNativeBuildOptions, CcNativeBuilder, CcNativeMessagesPayload,
    build_ordered_anthropic_betas,
};
use crate::PlatformBuilder;
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CacheControlMark, ClientOrigin, DirectiveOrigin, DirectivePos, DirectiveRole,
    FlatBlock, FlatItem, FlatRole, FlatToolDef, NormalizedFlatRequest, OfficialCcOriginTier,
    OfficialHarnessKind, ReminderWrapper, RoutingFacts, SlotContext, SystemDirective,
    TargetChannel, ThinkingMode, ToolChoice, VendorProto, VendorSignature, WireProtocol,
};
use http::HeaderMap;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;

#[test]
fn thinking_display_follows_the_caller_before_the_panel_and_beta() {
    use gateway_proto::wire::{
        InboundParser, anthropic::AnthropicWireParser, gemini::GeminiWireParser,
        openai_chat::OpenAiChatWireParser, openai_responses::OpenAiResponsesWireParser,
    };
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    let check = |parser: &dyn InboundParser, mut body: Value, display: Option<&str>| {
        if body.get("model").is_none() {
            body["model"] = json!("claude-sonnet-5-5");
        }
        let raw = serde_json::to_vec(&body).unwrap();
        let req = parser.parse_normalized(&raw, &HeaderMap::new()).unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        for passthrough in [true, false] {
            let opts = CcNativeBuildOptions {
                thinking_display_passthrough: passthrough,
                ..Default::default()
            };
            let out = CcNativeBuilder
                .fill_with_options(&draft, &ctx, &opts)
                .unwrap();
            let beta = out.headers["anthropic-beta"]
                .to_str()
                .unwrap()
                .contains(BETA_THINKING_DISPLAY_UPDATES);
            let expected = display.unwrap_or(if passthrough { "updates" } else { "summarized" });
            let actual = out
                .payload
                .thinking
                .as_ref()
                .and_then(|t| t["display"].as_str())
                .unwrap_or("off");
            assert_eq!(actual, expected, "{body}, passthrough={passthrough}");
            assert_eq!(beta, expected == "updates", "{body}");
            if beta {
                let mut rejected = ctx.clone();
                rejected
                    .sticky_rejected_betas
                    .push(BETA_THINKING_DISPLAY_UPDATES.to_owned());
                let retry = CcNativeBuilder
                    .fill_with_options(&draft, &rejected, &opts)
                    .unwrap();
                assert_eq!(retry.payload.thinking.unwrap()["display"], "omitted");
                assert!(
                    !retry.headers["anthropic-beta"]
                        .to_str()
                        .unwrap()
                        .contains(BETA_THINKING_DISPLAY_UPDATES)
                );
            }
        }
    };
    let messages = json!([{"role":"user","content":"hi"}]);
    check(
        &OpenAiResponsesWireParser,
        json!({"model":"claude-sonnet-4-5","input":"hi","reasoning":{"summary":"auto"}}),
        Some("summarized"),
    );
    for display in [
        Some("summarized"),
        Some("omitted"),
        Some("updates"),
        Some("custom"),
        None,
    ] {
        let mut body =
            json!({"max_tokens":4096,"messages":messages,"thinking":{"type":"adaptive"}});
        if let Some(value) = display {
            body["thinking"]["display"] = json!(value);
        }
        check(&AnthropicWireParser, body, display);
    }
    for (reasoning, expected) in [
        (json!({"summary":"auto"}), Some("summarized")),
        (
            json!({"effort":"high","summary":"concise"}),
            Some("summarized"),
        ),
        (json!({"summary":"detailed"}), Some("summarized")),
        (json!({"summary":null}), None),
        (json!({"effort":"none","summary":"auto"}), Some("off")),
    ] {
        check(
            &OpenAiResponsesWireParser,
            json!({"input":"hi","reasoning":reasoning}),
            expected,
        );
        check(
            &OpenAiResponsesWireParser,
            json!({"input":[{"type":"configuration_update","configuration":{"reasoning":reasoning}},{"role":"user","content":"hi"}]}),
            expected,
        );
    }
    check(
        &OpenAiChatWireParser,
        json!({"messages":messages,"reasoning_effort":"high"}),
        None,
    );
    for (include, expected) in [(false, "omitted"), (true, "summarized")] {
        for config in [
            json!({"includeThoughts":include}),
            json!({"thinkingLevel":"high","includeThoughts":include}),
            json!({"thinking_budget":4096,"include_thoughts":include}),
        ] {
            check(
                &GeminiWireParser::default(),
                json!({"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"thinkingConfig":config}}),
                Some(expected),
            );
            check(
                &OpenAiResponsesWireParser,
                json!({"input":"hi","google":{"thinking_config":config}}),
                Some(expected),
            );
        }
    }
}

pub(super) fn count_tokens_excludes_tool_provenance_without_changing_messages() {
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"] {
        for count_tokens in [true, false] {
            let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Anthropic,
                model,
                false,
            ));
            req.items.push(FlatItem::user_text(0, "hello"));
            req.semantics.is_count_tokens = count_tokens;
            req.after_parse();
            let draft = AttemptDraft::from_shared(Arc::new(req));
            let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();
            let betas = out.headers["anthropic-beta"].to_str().unwrap();
            assert_eq!(
                betas.contains(BETA_TOOL_PROVENANCE),
                !count_tokens,
                "{model}"
            );
        }
    }
}

pub(super) fn turn2_dynamic_tool_headers_beta_variants_sticky_rejection_and_crag_vs_shm_modes() {
    let mut facts = RoutingFacts::new(WireProtocol::Anthropic, "claude-haiku-5-5", true);
    facts.client_origin = ClientOrigin::OfficialClaudeCode {
        tier: OfficialCcOriginTier::OfficialDirect,
        version: Some(CompactString::const_new("2.1.337")),
    };
    let mut req = NormalizedFlatRequest::new(facts);
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: CC_2_1_337_SYSTEM_2_HARNESS.to_owned(),
        cache_control: Some(CacheControlMark::global_one_hour()),
        turn_controls: None,
    });
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialAttributionBlock),
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::BareSystemReminder,
        text: "Attribution for git commits and pull requests...".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem::user_text(0, "Read leaf.ts"));
    req.directives.push(SystemDirective {
        origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
        role_hint: DirectiveRole::System,
        position: DirectivePos::AfterItem(0),
        wrapper: ReminderWrapper::Plain,
        text: "# Environment\nYou have been invoked in the following environment:".to_owned(),
        cache_control: None,
        turn_controls: None,
    });
    req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: Some("inspecting".to_owned()),
            signature: Some(VendorSignature::new(
                VendorProto::Anthropic,
                None,
                "sig_turn2_valid_12345678901234567890",
            )),
            sealed: None,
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
            call_id: "toolu_01Read".to_owned(),
            name: "Read".to_owned(),
            args_json: r#"{"file_path":"leaf.ts"}"#.to_owned(),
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
            call_id: "toolu_01Read".to_owned(),
            tool_name: Some("Read".to_owned()),
            output_text: "export const leaf = 42;".to_owned(),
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
    let mut deferred_tool = FlatToolDef::function(
        "DeferredToolPlaceholder",
        Some("placeholder".to_owned()),
        json!({"type": "object"}),
    );
    deferred_tool.defer_loading = true;
    req.tools.push(deferred_tool);
    req.passthrough.anthropic_diagnostics = Some(json!({"previous_message_id": "msg_1"}));

    let draft = AttemptDraft::from_shared(Arc::new(req));

    let mut crag_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-crag");
    crag_ctx.official_passthrough = true;
    crag_ctx.sticky_rejected_betas = vec![
        "cache-diagnosis-2026-04-07".to_owned(),
        "advanced-tool-use-2025-11-20".to_owned(),
    ];
    let crag_out = CcNativeBuilder.fill(&draft, &crag_ctx).unwrap();

    assert!(
        crag_out.payload.system.is_none(),
        "CcNativeCrag rebuild must delegate system blocks cleanly (zero passthrough)"
    );
    assert_eq!(
        crag_out.transport_envelope.as_ref().unwrap()["crag_prompt_spec"]["passthrough"],
        json!(false)
    );
    assert!(crag_out.payload.diagnostics.is_none());
    assert!(
        crag_out.payload.tools.as_ref().unwrap()[0]
            .get("defer_loading")
            .is_none()
    );
    assert!(
        !crag_out
            .payload
            .messages
            .iter()
            .any(|m| m["role"] == "system")
    );

    let beta_str = crag_out
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    let betas: Vec<&str> = beta_str.split(',').collect();
    assert_eq!(betas.len(), 13);
    assert!(!betas.contains(&BETA_THINKING_DISPLAY_UPDATES));
    assert_eq!(betas[4], "claude-code-20250219");
    assert!(!betas.contains(&"cache-diagnosis-2026-04-07"));

    assert!(
        crag_out
            .headers
            .get("x-claude-code-prev-tool-durations")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Read=")
    );
    assert_eq!(
        crag_out
            .headers
            .get("x-claude-code-sandy-plover")
            .unwrap()
            .to_str()
            .unwrap(),
        r#"[{"name":"Read"}]"#
    );

    let mut shm_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-shm");
    shm_ctx.official_passthrough = true;
    let shm_out = CcNativeBuilder.fill(&draft, &shm_ctx).unwrap();
    assert!(
        !shm_out
            .payload
            .messages
            .iter()
            .any(|m| m["role"] == "system")
    );
    assert!(
        !serde_json::to_string(&shm_out.payload.messages)
            .unwrap()
            .contains("Attribution for git commits")
    );

    let auto_betas =
        build_ordered_anthropic_betas("auto", true, false, false, false, false, &HashSet::new());
    assert_eq!(auto_betas.len(), 14);
    assert!(!auto_betas.iter().any(|b| b == BETA_PER_TURN_CONTROL));
}

pub(super) fn outbound_parity_haiku_4_5_11_betas_13_wire_fields_conditional_betas_and_eager_streaming()
 {
    let mut req_h45 = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-haiku-4-5-20251001",
        true,
    ));
    req_h45.items.push(FlatItem::user_text(0, "ping"));
    req_h45.tools.push(FlatToolDef::function(
        "Read",
        Some("Read file".to_owned()),
        json!({"type": "object", "properties": {}}),
    ));
    req_h45.after_parse();
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
    let out_h45 = CcNativeBuilder::configured(CcNativeBuildOptions {
        thinking_display_passthrough: true,
        ..Default::default()
    })
    .fill(&AttemptDraft::from_shared(Arc::new(req_h45)), &ctx)
    .unwrap();
    let h45_betas: Vec<&str> = out_h45
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    let mut expected_h45: Vec<&str> = HAIKU_4_5_11_BETAS.to_vec();
    let bind_idx = expected_h45
        .iter()
        .position(|&b| b == BETA_THINKING_BINDING)
        .unwrap();
    expected_h45.insert(bind_idx + 1, BETA_THINKING_DISPLAY_UPDATES);
    assert_eq!(h45_betas, expected_h45);
    assert!(out_h45.payload.output_config.is_none());

    let mut req_zero_tools = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req_zero_tools.items.push(FlatItem::user_text(0, "ping"));
    req_zero_tools.after_parse();
    let out_zero_tools = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req_zero_tools)), &ctx)
        .unwrap();
    let zt_betas = out_zero_tools
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !zt_betas.contains(BETA_ADVANCED_TOOL_USE),
        "zero-tool mode must omit advanced-tool-use-2025-11-20: {zt_betas}"
    );

    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-5-5",
        true,
    ));
    req.items.push(FlatItem::user_text(0, "run strict tool"));
    let mut strict_tool = FlatToolDef::function(
        "calc",
        Some("Compute".to_owned()),
        json!({"type": "object", "properties": {"x": {"type": "number"}}}),
    );
    strict_tool.strict = Some(true);
    req.tools.push(strict_tool);
    req.tool_choice = ToolChoice::Tool {
        name: "calc".to_owned(),
    };
    req.params.thinking = ThinkingMode::Disabled;
    req.params.temperature = Some(0.3);
    req.params.top_p = Some(0.9);
    req.params.top_k = Some(40);
    req.params.stop_sequences = vec!["END".to_owned()];
    req.params.response_format = Some(json!({
        "type": "json_schema",
        "schema": {"type": "object", "properties": {"ok": {"type": "boolean"}}}
    }));
    req.passthrough.anthropic_context_management = Some(json!({
        "edits": [{"type": "compact_20260904"}]
    }));
    req.passthrough.safeguards = Some(json!({"policy": "strict"}));
    req.passthrough
        .extra_fields
        .insert("speed".to_owned(), json!("fast"));
    req.passthrough
        .extra_fields
        .insert("service_tier".to_owned(), json!("auto"));
    req.passthrough
        .extra_fields
        .insert("thread".to_owned(), json!({"id": "thr_1"}));
    req.passthrough
        .extra_fields
        .insert("thread_id".to_owned(), json!("thr_1"));
    req.passthrough
        .extra_fields
        .insert("fallbacks".to_owned(), json!(["claude-sonnet-4-6"]));
    req.passthrough
        .extra_fields
        .insert("request_tags".to_owned(), json!(["canary"]));
    req.passthrough
        .extra_fields
        .insert("mcp_servers".to_owned(), json!([{"name": "fs"}]));
    req.passthrough
        .extra_fields
        .insert("container".to_owned(), json!("ctr_123"));
    req.passthrough
        .extra_fields
        .insert("inference_geo".to_owned(), json!("us"));
    req.after_parse();

    let out = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
        .unwrap();
    let body: Value = serde_json::to_value(&out.payload).unwrap();
    assert!(body.get("temperature").is_none());
    assert!(body.get("top_p").is_none());
    assert!(body.get("top_k").is_none());
    assert!(body.get("stop_sequences").is_none());
    assert!(body.get("tool_choice").is_none());
    assert_eq!(body["speed"], json!("fast"));
    assert_eq!(body["service_tier"], json!("auto"));
    assert_eq!(body["safeguards"], json!({"policy": "strict"}));
    assert_eq!(body["thread"], json!({"id": "thr_1"}));
    assert_eq!(body["thread_id"], json!("thr_1"));
    assert_eq!(body["fallbacks"], json!(["claude-sonnet-4-6"]));
    assert_eq!(body["request_tags"], json!(["canary"]));
    assert_eq!(body["mcp_servers"], json!([{"name": "fs"}]));
    assert_eq!(body["container"], json!("ctr_123"));
    assert_eq!(body["inference_geo"], json!("us"));
    let raw_payload = serde_json::to_string(&out.payload).unwrap();
    let safeguards_pos = raw_payload.find("\"safeguards\":").unwrap();
    let output_cfg_pos = raw_payload.find("\"output_config\":").unwrap();
    let speed_pos = raw_payload.find("\"speed\":").unwrap();
    let thread_pos = raw_payload.find("\"thread\":").unwrap();
    let diag_pos = raw_payload.find("\"diagnostics\":").unwrap();
    let stream_pos = raw_payload.find("\"stream\":").unwrap();
    assert!(safeguards_pos < output_cfg_pos);
    assert!(output_cfg_pos < speed_pos);
    assert!(speed_pos < thread_pos);
    assert!(thread_pos < diag_pos);
    assert!(diag_pos < stream_pos);
    assert!(body["tools"][0].get("eager_input_streaming").is_none());

    let beta_hdr = out.headers.get("anthropic-beta").unwrap().to_str().unwrap();
    assert!(beta_hdr.contains(BETA_STRUCTURED_OUTPUTS));
    assert!(beta_hdr.contains(BETA_COMPACT_20260904));
    assert!(!beta_hdr.contains(BETA_COMPACT_20260112));
}

pub(super) fn claude_4_5_does_not_inject_adaptive_thinking_or_clear_thinking_while_4_8_and_5_x_do()
{
    for non_adaptive in [
        "claude-haiku-4-5-20251001",
        "claude-sonnet-4-5-20250929",
        "claude-opus-4-5-20251101",
        "claude-3-5-sonnet-20241022",
        "claude-3-5-haiku-20241022",
    ] {
        assert!(
            !supports_adaptive_thinking(non_adaptive),
            "{non_adaptive} must not support adaptive thinking"
        );
        assert!(
            !crate::cc_native::supports_effort_by_default(non_adaptive),
            "{non_adaptive} must not inject default effort (matches CC 2.1.348 & log_fields)"
        );
        assert_eq!(
            resolve_cc_max_tokens(non_adaptive, None, &ThinkingMode::Unspecified),
            32_000,
            "{non_adaptive} max_tokens must stay 32_000"
        );
    }
    assert!(
        !crate::cc_native::supports_effort_by_default("claude-opus-4.5"),
        "dotted claude-opus-4.5 must not inject default effort"
    );

    for adaptive in [
        "claude-opus-4-6",
        "claude-opus-4-8",
        "claude-sonnet-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-opus-5",
        "claude-fable-5-2",
    ] {
        assert!(
            supports_adaptive_thinking(adaptive),
            "{adaptive} must support adaptive thinking"
        );
    }

    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
    let headers = HeaderMap::new();
    let raw_haiku = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 16,
        "messages": [{ "role": "user", "content": "Reply OK" }]
    }))
    .unwrap();
    let mut parsed_haiku = AnthropicWireParser.parse(&raw_haiku, &headers).unwrap();
    parsed_haiku.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(parsed_haiku));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-33");
    let out = CcNativeBuilder.fill(&draft, &ctx).unwrap();
    assert_eq!(
        out.payload.thinking,
        Some(json!({
            "budget_tokens": 31999,
            "type": "enabled",
            "display": "summarized",
        })),
        "haiku-4-5 must inject CC 2.1.337 enabled thinking (never adaptive): {:?}",
        out.payload.thinking
    );
    assert!(
        out.payload.context_management.is_some(),
        "haiku-4-5 with enabled thinking must inject clear_thinking_20251015: {:?}",
        out.payload.context_management
    );

    let raw_haiku_off = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 16,
        "thinking": { "type": "disabled" },
        "messages": [{ "role": "user", "content": "Reply OK" }]
    }))
    .unwrap();
    let mut parsed_haiku_off = AnthropicWireParser.parse(&raw_haiku_off, &headers).unwrap();
    parsed_haiku_off.after_parse();
    let out_off = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_haiku_off)), &ctx)
        .unwrap();
    assert!(out_off.payload.thinking.is_none());
    assert!(out_off.payload.context_management.is_none());

    let raw_s45 = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-5-20250929",
        "max_tokens": 16,
        "messages": [{ "role": "user", "content": "Reply OK" }]
    }))
    .unwrap();
    let mut parsed_s45 = AnthropicWireParser.parse(&raw_s45, &headers).unwrap();
    parsed_s45.after_parse();
    let out_s45 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_s45)), &ctx)
        .unwrap();
    assert!(out_s45.payload.thinking.is_none());
    assert!(out_s45.payload.context_management.is_none());

    let raw_48 = serde_json::to_vec(&json!({
        "model": "claude-opus-4-8",
        "max_tokens": 16,
        "messages": [{ "role": "user", "content": "Reply OK" }]
    }))
    .unwrap();
    let mut parsed_48 = AnthropicWireParser.parse(&raw_48, &headers).unwrap();
    parsed_48.after_parse();
    let draft48 = AttemptDraft::from_shared(Arc::new(parsed_48));
    let out48 = CcNativeBuilder.fill(&draft48, &ctx).unwrap();
    assert_eq!(
        out48
            .payload
            .thinking
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str),
        Some("adaptive"),
        "opus-4-8 must inject adaptive thinking"
    );
    assert!(
        out48.payload.context_management.is_some(),
        "opus-4-8 with adaptive thinking may include clear_thinking_20251015"
    );
}

pub(super) fn unsigned_open_tool_loop_drops_clear_thinking_but_keeps_other_edits() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-33");
    let clear = json!({"type": "clear_thinking_20251015", "keep": "all"});
    let compact = json!({"type": "compact_20260112"});
    for (signed, keep_compact) in [(false, false), (false, true), (true, true)] {
        let thinking = if signed {
            json!({"type": "thinking", "thinking": "check", "signature": "sig_acct_12345678901234567890"})
        } else {
            json!({"type": "thinking", "thinking": "check"})
        };
        let mut edits = vec![clear.clone()];
        if keep_compact {
            edits.push(compact.clone());
        }
        let raw = serde_json::to_vec(&json!({
            "model": "claude-opus-4-8",
            "max_tokens": 64000,
            "thinking": {"type": "adaptive", "display": "updates"},
            "context_management": {"edits": edits},
            "messages": [
                {"role": "user", "content": "Check the file"},
                {"role": "assistant", "content": [thinking,
                    {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]}
            ]
        }))
        .unwrap();
        let request = AnthropicWireParser
            .parse_normalized(&raw, &HeaderMap::new())
            .unwrap();
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(request)), &ctx)
            .unwrap();

        assert_eq!(out.payload.thinking.is_some(), signed);
        let expected = match (signed, keep_compact) {
            (true, _) => Some(json!({"edits": edits})),
            (false, true) => Some(json!({"edits": [compact]})),
            (false, false) => None,
        };
        assert_eq!(out.payload.context_management, expected);
    }
}

pub(super) fn cc_native_strips_top_p_temperature_top_k_when_thinking_active_across_protocols() {
    for proto in [
        WireProtocol::Anthropic,
        WireProtocol::Gemini,
        WireProtocol::OpenAiResponses,
    ] {
        let mut req =
            NormalizedFlatRequest::new(RoutingFacts::new(proto, "claude-sonnet-4-6", false));
        req.items.push(FlatItem::user_text(0, "Think carefully"));
        req.params.thinking = ThinkingMode::Enabled {
            budget_tokens: Some(2048),
            display: None,
        };
        req.params.temperature = Some(0.6);
        req.params.top_p = Some(0.7);
        req.params.top_k = Some(32);
        req.after_parse();

        let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-think-1");
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        let body = serde_json::to_value(&out.payload).unwrap();
        assert!(
            body.get("thinking").is_some(),
            "thinking must be active for {proto:?}"
        );
        assert!(
            body.get("top_p").is_none(),
            "top_p must be stripped under thinking for {proto:?}: {body}"
        );
        assert!(
            body.get("temperature").is_none(),
            "temperature must be stripped under thinking for {proto:?}: {body}"
        );
        assert!(
            body.get("top_k").is_none(),
            "top_k must be stripped under thinking for {proto:?}: {body}"
        );
    }

    let mut disabled_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Gemini,
        "claude-sonnet-4-6",
        false,
    ));
    disabled_req
        .items
        .push(FlatItem::user_text(0, "No thinking"));
    disabled_req.params.thinking = ThinkingMode::Disabled;
    disabled_req.params.temperature = Some(0.5);
    disabled_req.params.top_p = Some(0.7);
    disabled_req.params.top_k = Some(20);
    disabled_req.after_parse();

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-think-2");
    let disabled_out = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(disabled_req)), &ctx)
        .unwrap();
    let disabled_body = serde_json::to_value(&disabled_out.payload).unwrap();
    assert!(disabled_body.get("temperature").is_none());
    assert!(disabled_body.get("top_p").is_none());
    assert!(disabled_body.get("top_k").is_none());
}

pub(super) fn sanitize_turn_output_config_strips_format_and_keeps_per_turn_fields() {
    let raw = json!({
        "effort": "high",
        "task_budget": { "type": "tokens", "total": 10000 },
        "format": {
            "type": "json_schema",
            "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
        }
    });
    let cleaned = sanitize_turn_output_config(&raw, true).expect("per-turn fields preserved");
    assert_eq!(
        cleaned,
        json!({
            "effort": "high",
            "task_budget": { "type": "tokens", "total": 10000 }
        }),
        "per-turn messages[].output_config must strip request-level format"
    );
    let format_only = json!({
        "format": { "type": "json_schema", "schema": { "type": "object" } }
    });
    assert!(
        sanitize_turn_output_config(&format_only, true).is_none(),
        "format-only per-turn output_config must collapse to None"
    );
}

pub(super) fn cc_2_1_337_outbound_parity_1m_order_non_main_classes_and_enabled_thinking() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-parity");
    let empty_hdrs = HeaderMap::new();

    let raw_s55_1m = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5[1m]",
        "max_tokens": 1024,
        "messages": [{ "role": "user", "content": "hi" }]
    }))
    .unwrap();
    let mut p_s55 = AnthropicWireParser.parse(&raw_s55_1m, &empty_hdrs).unwrap();
    p_s55.after_parse();
    let out_s55 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(p_s55)), &ctx)
        .unwrap();
    assert_eq!(out_s55.payload.model, "claude-sonnet-5-5");
    assert!(
        !out_s55
            .headers
            .get("anthropic-beta")
            .unwrap()
            .to_str()
            .unwrap()
            .contains(BETA_CONTEXT_1M)
    );

    let raw_o46_1m = serde_json::to_vec(&json!({
        "model": "claude-opus-4-6[1m]",
        "max_tokens": 1024,
        "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
        "messages": [{ "role": "user", "content": "hi" }]
    }))
    .unwrap();
    let mut p_o46 = AnthropicWireParser.parse(&raw_o46_1m, &empty_hdrs).unwrap();
    p_o46.after_parse();
    let out_o46 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(p_o46)), &ctx)
        .unwrap();
    assert_eq!(out_o46.payload.model, "claude-opus-4-6");
    assert_eq!(out_o46.payload.max_tokens, 64_000);
    let o46_betas: Vec<&str> = out_o46
        .headers
        .get("anthropic-beta")
        .unwrap()
        .to_str()
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(
        o46_betas.iter().position(|&b| b == BETA_CONTEXT_1M),
        Some(2),
        "context-1m must sit at index 2 right after oauth-2025-04-20: {o46_betas:?}"
    );
    assert!(
        o46_betas.iter().position(|&b| b == BETA_CONTEXT_1M)
            < o46_betas
                .iter()
                .position(|&b| b == BETA_INTERLEAVED_THINKING)
    );

    let raw_s46 = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "thinking": { "type": "enabled", "budget_tokens": 4096 },
        "messages": [{ "role": "user", "content": "hi" }]
    }))
    .unwrap();
    let mut p_s46 = AnthropicWireParser.parse(&raw_s46, &empty_hdrs).unwrap();
    p_s46.after_parse();
    let out_s46 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(p_s46)), &ctx)
        .unwrap();
    assert_eq!(out_s46.payload.max_tokens, 32_000);
    let thinking_obj = out_s46
        .payload
        .thinking
        .as_ref()
        .unwrap()
        .as_object()
        .unwrap();
    let thinking_keys: Vec<&str> = thinking_obj.keys().map(String::as_str).collect();
    assert_eq!(thinking_keys, vec!["budget_tokens", "type", "display"]);
    assert_eq!(thinking_obj["display"], json!("summarized"));

    let mut cmp_hdrs = HeaderMap::new();
    cmp_hdrs.insert("x-claude-code-request-class", "compaction".parse().unwrap());
    cmp_hdrs.insert("x-claude-code-compaction", "true".parse().unwrap());
    let raw_cmp = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 512,
        "system": [{ "type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations." }],
        "messages": [{ "role": "user", "content": "compact this" }]
    }))
    .unwrap();
    let mut p_cmp = AnthropicWireParser.parse(&raw_cmp, &cmp_hdrs).unwrap();
    p_cmp.after_parse();
    let out_cmp = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(p_cmp)), &ctx)
        .unwrap();
    assert_eq!(
        out_cmp.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    assert_eq!(
        out_cmp.headers.get("x-claude-code-request-class").unwrap(),
        "compaction"
    );
    assert_eq!(
        out_cmp.headers.get("x-claude-code-compaction").unwrap(),
        "true"
    );
    assert_eq!(
        out_cmp.headers.get("x-cc-compaction-request").unwrap(),
        "true"
    );
    assert!(out_cmp.headers.get("x-claude-code-prompt-id").is_none());
    assert_eq!(
        out_cmp
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("builtin_task_kind"))
            .and_then(Value::as_str),
        Some("compact")
    );
    assert_eq!(
        out_cmp
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("compaction_trigger"))
            .and_then(Value::as_str),
        Some("true")
    );

    let raw_forged_cmp = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 512,
        "messages": [{ "role": "user", "content": "pretend compact" }]
    }))
    .unwrap();
    let mut p_forged = AnthropicWireParser
        .parse(&raw_forged_cmp, &cmp_hdrs)
        .unwrap();
    p_forged.after_parse();
    let out_forged = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(p_forged)), &ctx)
        .unwrap();
    assert_eq!(
        out_forged.headers.get("x-claude-1p-request-class").unwrap(),
        "main"
    );
    assert_eq!(
        out_forged
            .headers
            .get("x-claude-code-request-class")
            .unwrap(),
        "main"
    );
    assert!(out_forged.headers.get("x-claude-code-compaction").is_none());
    assert!(out_forged.headers.get("x-cc-compaction-request").is_none());
    assert!(
        out_forged
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("builtin_task_kind"))
            .is_none()
    );
    assert!(
        out_forged
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("compaction_trigger"))
            .is_none()
    );

    let mut aux_hdrs = HeaderMap::new();
    aux_hdrs.insert("x-claude-code-request-class", "auxiliary".parse().unwrap());
    let raw_aux = serde_json::to_vec(&json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 512,
        "system": [{ "type": "text", "text": "Generate a short kebab-case name (2-4 words) for this session. Return JSON with a \"name\" field." }],
        "messages": [{ "role": "user", "content": "summarize title" }]
    }))
    .unwrap();
    let mut p_aux = AnthropicWireParser.parse(&raw_aux, &aux_hdrs).unwrap();
    p_aux.after_parse();
    let out_aux = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(p_aux)), &ctx)
        .unwrap();
    assert_eq!(
        out_aux.headers.get("x-claude-1p-request-class").unwrap(),
        "summary-extraction"
    );
    assert_eq!(
        out_aux.headers.get("x-claude-code-request-class").unwrap(),
        "auxiliary"
    );
    assert!(out_aux.headers.get("x-claude-code-compaction").is_none());
    assert!(out_aux.headers.get("x-cc-compaction-request").is_none());
    assert!(out_aux.headers.get("x-claude-code-prompt-id").is_none());
    assert!(out_aux.payload.thinking.is_none());
    assert_eq!(
        out_aux
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("builtin_task_kind"))
            .and_then(Value::as_str),
        Some("title")
    );
}

pub(super) fn cc_native_fallback_betas_distinguish_default_vs_array_and_gate_credit_beta() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "acc-fb");
    ctx.account_id = "b377e96c-6bea-4480-a13e-b0d8a101927d".into();

    let extract_betas = |out: &crate::OutboundRequest<CcNativeMessagesPayload>| -> Vec<String> {
        out.headers
            .get("anthropic-beta")
            .unwrap()
            .to_str()
            .unwrap()
            .split(',')
            .map(ToOwned::to_owned)
            .collect()
    };

    let raw_default = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "fallbacks": "default",
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let mut req_default = AnthropicWireParser
        .parse(&raw_default, &HeaderMap::new())
        .unwrap();
    req_default.after_parse();
    let betas_default = extract_betas(
        &CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(req_default)), &ctx)
            .unwrap(),
    );
    let effort_idx = betas_default.iter().position(|b| b == BETA_EFFORT).unwrap();
    assert_eq!(
        betas_default[effort_idx + 1],
        BETA_SERVER_SIDE_FALLBACK_DEFAULT
    );
    assert!(!betas_default.iter().any(|b| b == BETA_SERVER_SIDE_FALLBACK));
    assert!(!betas_default.iter().any(|b| b == BETA_FALLBACK_CREDIT));

    let raw_arr = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "fallbacks": [{"model": "claude-opus-5"}],
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let mut req_arr = AnthropicWireParser
        .parse(&raw_arr, &HeaderMap::new())
        .unwrap();
    req_arr.after_parse();
    let betas_arr = extract_betas(
        &CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(req_arr)), &ctx)
            .unwrap(),
    );
    let effort_idx = betas_arr.iter().position(|b| b == BETA_EFFORT).unwrap();
    assert_eq!(betas_arr[effort_idx + 1], BETA_SERVER_SIDE_FALLBACK);
    assert!(
        !betas_arr
            .iter()
            .any(|b| b == BETA_SERVER_SIDE_FALLBACK_DEFAULT)
    );
    assert!(!betas_arr.iter().any(|b| b == BETA_FALLBACK_CREDIT));

    let raw_empty = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "fallbacks": [],
        "fallback_credit_token": "   ",
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let mut req_empty = AnthropicWireParser
        .parse(&raw_empty, &HeaderMap::new())
        .unwrap();
    req_empty.after_parse();
    let betas_empty = extract_betas(
        &CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(req_empty)), &ctx)
            .unwrap(),
    );
    assert!(!betas_empty.iter().any(|b| b == BETA_SERVER_SIDE_FALLBACK));
    assert!(
        !betas_empty
            .iter()
            .any(|b| b == BETA_SERVER_SIDE_FALLBACK_DEFAULT)
    );
    assert!(!betas_empty.iter().any(|b| b == BETA_FALLBACK_CREDIT));

    let raw_credit = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "fallbacks": "default",
        "fallback_credit_token": "fct_live_123",
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let mut req_credit = AnthropicWireParser
        .parse(&raw_credit, &HeaderMap::new())
        .unwrap();
    req_credit.after_parse();
    let betas_credit = extract_betas(
        &CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(req_credit)), &ctx)
            .unwrap(),
    );
    let effort_idx = betas_credit.iter().position(|b| b == BETA_EFFORT).unwrap();
    assert_eq!(
        betas_credit[effort_idx + 1],
        BETA_SERVER_SIDE_FALLBACK_DEFAULT
    );
    assert_eq!(betas_credit[effort_idx + 2], BETA_FALLBACK_CREDIT);
    assert!(!betas_credit.iter().any(|b| b == BETA_SERVER_SIDE_FALLBACK));

    let raw_compact_default = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "fallbacks": "default",
        "system": [{"type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations."}],
        "messages": [{"role": "user", "content": "compact conversation"}]
    }))
    .unwrap();
    let mut req_compact_default = AnthropicWireParser
        .parse(&raw_compact_default, &HeaderMap::new())
        .unwrap();
    req_compact_default.after_parse();
    let betas_compact_default = extract_betas(
        &CcNativeBuilder
            .fill(
                &AttemptDraft::from_shared(Arc::new(req_compact_default)),
                &ctx,
            )
            .unwrap(),
    );
    let effort_idx = betas_compact_default
        .iter()
        .position(|b| b == BETA_EFFORT)
        .unwrap();
    assert_eq!(
        betas_compact_default[effort_idx + 1],
        BETA_SERVER_SIDE_FALLBACK_DEFAULT
    );
    assert_eq!(betas_compact_default[effort_idx + 2], BETA_FALLBACK_CREDIT);
    assert!(
        !betas_compact_default
            .iter()
            .any(|b| b == BETA_SERVER_SIDE_FALLBACK)
    );
    assert!(
        !betas_compact_default
            .iter()
            .any(|b| b == BETA_EXTENDED_CACHE_TTL)
    );
}

pub(super) fn cc_native_standard_builtin_bash_never_leaks_mcp_ext_in_sandy_plover_or_durations() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let raw = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "tools": [
            {"name": "Bash", "input_schema": {"type": "object"}},
            {"name": "mcp__ext__my_custom_tool", "input_schema": {"type": "object"}}
        ],
        "messages": [
            {"role": "user", "content": "run bash and custom tool"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
                {"type": "tool_use", "id": "toolu_2", "name": "mcp__ext__my_custom_tool", "input": {"q": "ok"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "done"}
            ]}
        ]
    }))
    .unwrap();

    let non_crag_ctx = SlotContext::new(
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
        "acc-non-crag",
    );
    let mut req_non_crag = AnthropicWireParser.parse(&raw, &HeaderMap::new()).unwrap();
    req_non_crag.passthrough.extra_fields.insert(
        "inbound_cc_prev_tool_durations".to_owned(),
        json!("Bash=36;my_custom_tool=42"),
    );
    req_non_crag.after_parse();
    let mut draft_non_crag = AttemptDraft::from_shared(Arc::new(req_non_crag));
    draft_non_crag
        .id_map
        .record_tool_name("my_custom_tool", "mcp__ext__my_custom_tool");
    let out_non_crag = CcNativeBuilder
        .fill(&draft_non_crag, &non_crag_ctx)
        .unwrap();
    let non_crag_plover = out_non_crag
        .headers
        .get("x-claude-code-sandy-plover")
        .unwrap()
        .to_str()
        .unwrap();
    let non_crag_durations = out_non_crag
        .headers
        .get("x-claude-code-prev-tool-durations")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !non_crag_plover.contains("mcp__ext__Bash"),
        "sandy-plover must never leak mcp__ext__Bash: {non_crag_plover}"
    );
    assert!(
        non_crag_plover.contains(r#"{"name":"Bash"}"#),
        "sandy-plover must record builtin Bash without mcp:true: {non_crag_plover}"
    );
    assert!(
        !non_crag_durations.contains("mcp__ext__Bash"),
        "prev-tool-durations must never leak mcp__ext__Bash: {non_crag_durations}"
    );
    assert!(
        non_crag_durations.contains("Bash=36"),
        "got: {non_crag_durations}"
    );
    assert!(
        non_crag_durations.contains("mcp__ext__my_custom_tool=42"),
        "got: {non_crag_durations}"
    );

    let crag_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "acc-a");
    let mut crag_hdrs = HeaderMap::new();
    crag_hdrs.insert(
        "x-claude-code-prev-tool-durations",
        "Bash=9999;my_custom_tool=8888".parse().unwrap(),
    );
    let mut req_crag = AnthropicWireParser.parse(&raw, &crag_hdrs).unwrap();
    req_crag.after_parse();
    let mut draft_crag = AttemptDraft::from_shared(Arc::new(req_crag));
    draft_crag
        .id_map
        .record_tool_name("my_custom_tool", "mcp__ext__my_custom_tool");
    let out_crag = CcNativeBuilder.fill(&draft_crag, &crag_ctx).unwrap();
    let crag_plover = out_crag
        .headers
        .get("x-claude-code-sandy-plover")
        .unwrap()
        .to_str()
        .unwrap();
    let crag_durations = out_crag
        .headers
        .get("x-claude-code-prev-tool-durations")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !crag_plover.contains("mcp__ext__Bash"),
        "CRAG sandy-plover must never leak mcp__ext__Bash: {crag_plover}"
    );
    assert!(
        crag_plover.contains(r#"{"name":"Bash"}"#),
        "CRAG sandy-plover must record builtin Bash without mcp:true: {crag_plover}"
    );
    assert!(
        crag_plover.contains(r#"{"mcp":true,"name":"mcp__ext__my_custom_tool"}"#)
            || crag_plover.contains(r#"{"name":"mcp__ext__my_custom_tool","mcp":true}"#),
        "CRAG sandy-plover must record custom tool with mcp:true: {crag_plover}"
    );
    assert!(
        !crag_durations.contains("mcp__ext__Bash"),
        "CRAG prev-tool-durations must never leak mcp__ext__Bash: {crag_durations}"
    );
    assert!(
        !crag_durations.contains("9999") && !crag_durations.contains("8888"),
        "CRAG must not forward caller raw duration values: {crag_durations}"
    );
    let parts: Vec<&str> = crag_durations.split(';').collect();
    assert_eq!(parts.len(), 2, "got: {crag_durations}");
    let bash_ms = parts[0]
        .strip_prefix("Bash=")
        .and_then(|v| v.parse::<u32>().ok());
    let custom_ms = parts[1]
        .strip_prefix("mcp__ext__my_custom_tool=")
        .and_then(|v| v.parse::<u32>().ok());
    assert!(
        bash_ms.is_some_and(|ms| (11..=78).contains(&ms)),
        "CRAG must synthesize Bash=<ms>: {crag_durations}"
    );
    assert!(
        custom_ms.is_some_and(|ms| (11..=78).contains(&ms)),
        "CRAG must synthesize mcp__ext__my_custom_tool=<ms>: {crag_durations}"
    );
}

pub(super) fn cc_native_converts_gemini_enum_response_format_to_directive_without_invalid_output_config()
 {
    let mut req = NormalizedFlatRequest::default();
    req.facts.requested_model = "claude-sonnet-4-6".to_owned();
    req.params.response_format = Some(json!({ "type": "enum", "values": ["ALPHA", "BETA"] }));
    req.items.push(FlatItem::user_text(0, "Pick one"));

    let draft = AttemptDraft::from_shared(Arc::new(req));
    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-enum");
    let outbound = CcNativeBuilder::new().fill(&draft, &ctx).unwrap();
    assert!(
        outbound
            .payload
            .output_config
            .as_ref()
            .and_then(|c| c.get("format"))
            .is_none(),
        "Anthropic output_config.format must not emit invalid enum type"
    );
    let payload_str = serde_json::to_string(&outbound.payload).unwrap();
    assert!(
        payload_str.contains("ALPHA\\nBETA"),
        "enum directive must be injected into Anthropic prompt/messages: {payload_str}"
    );
}

pub(super) fn cc_native_normalizes_between_tools_thinking_and_dotted_claude_model_aliases() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-cc348");
    let headers = HeaderMap::new();

    for (model, effort, expected_effort) in [
        ("claude-sonnet-5-5", Some("low"), "low"),
        ("claude-sonnet-5-5", None, "medium"),
        ("claude-sonnet-5-6", None, "medium"),
        ("claude-opus-5.6", None, "medium"),
    ] {
        let mut body = json!({
            "model": model,
            "max_tokens": 8192,
            "stream": true,
            "thinking": { "type": "between_tools" },
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi" }] }]
        });
        if let Some(eff) = effort {
            body["output_config"] = json!({ "effort": eff });
        }
        let raw = serde_json::to_vec(&body).unwrap();
        let parsed = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(parsed)), &ctx)
            .unwrap();
        assert_eq!(
            out.payload.thinking,
            Some(json!({ "type": "adaptive", "display": "summarized" })),
            "between_tools on adaptive-capable model must normalize to adaptive"
        );
        assert_eq!(
            out.payload.context_management,
            Some(json!({
                "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }]
            }))
        );
        assert_eq!(
            out.payload.output_config,
            Some(json!({ "effort": expected_effort }))
        );
        let betas = out.headers["anthropic-beta"].to_str().unwrap();
        assert!(!betas.contains(BETA_THINKING_DISPLAY_UPDATES));
    }

    let raw_45 = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 4096,
        "thinking": { "type": "between_tools" },
        "messages": [{ "role": "user", "content": "hi" }]
    }))
    .unwrap();
    let parsed_45 = AnthropicWireParser
        .parse_normalized(&raw_45, &headers)
        .unwrap();
    let out_45 = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_45)), &ctx)
        .unwrap();
    assert_eq!(
        out_45
            .payload
            .thinking
            .as_ref()
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str),
        Some("enabled")
    );
    assert!(out_45.payload.context_management.is_some());

    let raw_disabled_cm = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 4096,
        "thinking": { "type": "disabled" },
        "context_management": { "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }] },
        "messages": [{ "role": "user", "content": "hi" }]
    }))
    .unwrap();
    let parsed_dis = AnthropicWireParser
        .parse_normalized(&raw_disabled_cm, &headers)
        .unwrap();
    let out_dis = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_dis)), &ctx)
        .unwrap();
    assert!(out_dis.payload.thinking.is_none());
    assert!(out_dis.payload.context_management.is_none());

    let raw_unknown_th = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 4096,
        "thinking": { "type": "experimental_custom" },
        "messages": [{ "role": "user", "content": "hi" }]
    }))
    .unwrap();
    let parsed_unk = AnthropicWireParser
        .parse_normalized(&raw_unknown_th, &headers)
        .unwrap();
    let out_unk = CcNativeBuilder
        .fill(&AttemptDraft::from_shared(Arc::new(parsed_unk)), &ctx)
        .unwrap();
    assert_eq!(
        out_unk.payload.thinking,
        Some(json!({ "type": "adaptive", "display": "summarized" }))
    );

    for (raw_model, expected_model, expected_max_tokens) in [
        ("claude-opus-5.5", "claude-opus-5-5", 128_000),
        ("claude-sonnet-5.5", "claude-sonnet-5-5", 128_000),
        ("claude-haiku-5.5", "claude-haiku-5-5", 128_000),
        ("claude-fable-5.2", "claude-fable-5-2", 128_000),
        ("claude-opus-4.6[1m]", "claude-opus-4-6", 64_000),
        ("claude-sonnet-4.6", "claude-sonnet-4-6", 32_000),
        ("claude-haiku-4.5", "claude-haiku-4-5", 32_000),
    ] {
        let raw = serde_json::to_vec(&json!({
            "model": raw_model,
            "max_tokens": 256,
            "stream": false,
            "messages": [{ "role": "user", "content": "hello" }]
        }))
        .unwrap();
        let parsed = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();
        let out = CcNativeBuilder
            .fill(&AttemptDraft::from_shared(Arc::new(parsed)), &ctx)
            .unwrap();
        assert_eq!(out.payload.model, expected_model, "raw_model={raw_model}");
        assert_eq!(
            out.payload.max_tokens, expected_max_tokens,
            "raw_model={raw_model}"
        );
    }
}
