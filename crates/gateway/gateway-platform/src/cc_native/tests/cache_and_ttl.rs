use super::super::*;
#[allow(unused_imports)]
use super::helpers::{count_cache_control, extract_top_level_json_keys};
#[allow(unused_imports)]
use crate::UpstreamEventDecoder;
#[allow(unused_imports)]
use gateway_ir::{
    CC_USER_INSTRUCTIONS_OVERRIDE_PREAMBLE, CacheControlMark, ClientOrigin, DirectiveOrigin,
    DirectivePos, DirectiveRole, FlatItem, FlatMedia, FlatResultCollector, FlatRole,
    FlatStopReason, FlatStreamEvent, FlatToolDef, MediaKind, MediaSource, NormalizedFlatRequest,
    OfficialCcOriginTier, OfficialHarnessKind, ReminderWrapper, RoutingFacts, SystemDirective,
    ThinkingMode, ToolChoice, TurnControls, VendorSignature, WireProtocol,
};
#[allow(unused_imports)]
use http::{HeaderMap, HeaderValue};
#[allow(unused_imports)]
use std::sync::Arc;

pub(super) fn d2_multi_breakpoint_and_d9_pdf_document_citations_preserved_under_official_full() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
    let headers = HeaderMap::new();
    let raw_req = serde_json::to_vec(&json!({
        "model": "claude-opus-5-5",
        "max_tokens": 256,
        "system": [
            {
                "type": "text",
                "text": "Long cached domain guide A for D2 multi-breakpoint prompt caching.",
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            }
        ],
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "document",
                        "title": "quarterly-report.pdf",
                        "context": "Q4 financial appendix",
                        "citations": { "enabled": true },
                        "source": {
                            "type": "base64",
                            "media_type": "application/pdf",
                            "data": "JVBERi0xLjQK"
                        },
                        "cache_control": { "type": "ephemeral", "ttl": "1h" }
                    },
                    { "type": "text", "text": "Summarize the PDF and cite Token-XYZ-991." }
                ]
            },
            { "role": "assistant", "content": [{ "type": "text", "text": "Understood." }] },
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "Follow-up turn with third explicit breakpoint.",
                        "cache_control": { "type": "ephemeral", "ttl": "5m" }
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let mut parsed = AnthropicWireParser.parse(&raw_req, &headers).unwrap();
    parsed.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(parsed));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-d2-d9");
    ctx.fixed_official = true;
    ctx.persona_preset = Some(CompactString::const_new("official_full"));

    let out_slim = CcNativeBuilder.fill(&draft, &ctx).unwrap();
    assert!(out_slim.payload.system.is_none());
    let slim_msg_cc_count: usize = out_slim
        .payload
        .messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
        .count();
    assert_eq!(
        slim_msg_cc_count, 2,
        "Scheme A (#4195): relocated system[0] drops its static m0 breakpoint; PDF + turn-2 caller breakpoints survive within <= 4 - reserved(2)"
    );

    let out = CcNativeBuilder
        .fill_with_options(
            &draft,
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                ..Default::default()
            },
        )
        .unwrap();

    // D9: PDF `title`, `context`, and `citations` must survive into outbound `messages[0]`.
    let msg0_blocks = out.payload.messages[0]["content"].as_array().unwrap();
    let relocated_sys0 = msg0_blocks
        .iter()
        .find(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains("Long cached domain guide A"))
        })
        .expect("relocated system[0] text present");
    assert!(
        relocated_sys0.get("cache_control").is_none(),
        "Scheme A (#4195): relocated system[0] must not carry static cache_control into messages[0]"
    );
    let pdf_blk = msg0_blocks
        .iter()
        .find(|b| b["type"] == "document")
        .expect("pdf document block present");
    assert_eq!(pdf_blk["title"], "quarterly-report.pdf");
    assert_eq!(pdf_blk["context"], "Q4 financial appendix");
    assert_eq!(pdf_blk["citations"], json!({ "enabled": true }));

    // D2 + Scheme A: both caller message breakpoints (PDF doc B + turn-2 text C) and both
    // gateway system breakpoints (`system[2]` + `system[3]`) fit cleanly within `<= 4`.
    let sys = out.payload.system.as_ref().unwrap();
    assert!(
        sys[2].get("cache_control").is_some(),
        "static system[2] kept"
    );
    assert!(
        sys[3].get("cache_control").is_some(),
        "dynamic system[3] kept because Scheme A freed the static m0 slot (total == 4)"
    );

    let msg_cc_count: usize = out
        .payload
        .messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
        .count();
    assert_eq!(
        msg_cc_count, 2,
        "PDF doc B + turn-2 text C caller breakpoints must survive"
    );
    assert!(pdf_blk.get("cache_control").is_some());
}

pub(super) fn codebuddy_system_block_and_1h_breakpoint_relocated_into_messages_while_official_cc_dropped()
 {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;

    let codebuddy_system = concat!(
        "You are CodeBuddy Code.\n\n",
        "You are an interactive CLI tool that helps users with software engineering tasks.\n\n",
        "# Tone and style\nKeep answers brief.\n\n",
        "# Doing tasks\nAlways verify edits.\n\n",
        "<codebuddy_background_info>\nYou are powered by the model named eval-model.\n</codebuddy_background_info>"
    );
    let raw_cb = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "system": [{
            "type": "text",
            "text": codebuddy_system,
            "cache_control": { "type": "ephemeral", "ttl": "1h" }
        }],
        "messages": [{"role": "user", "content": "Hello CodeBuddy"}]
    }))
    .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("claude-cli/2.1.339 (external, cli)"),
    );
    let parsed_cb = AnthropicWireParser
        .parse_normalized(&raw_cb, &hdrs)
        .unwrap();
    let draft_cb = AttemptDraft::from_shared(Arc::new(parsed_cb));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-cb-1");
    ctx.persona_preset = Some(CompactString::const_new("official_full"));
    ctx.fixed_official = true;

    let out_cb = CcNativeBuilder::new()
        .fill_with_options(&draft_cb, &ctx, &CcNativeBuildOptions::default())
        .unwrap();
    let msg0_blocks = out_cb.payload.messages[0]["content"]
        .as_array()
        .expect("messages[0].content array");
    let relocated = msg0_blocks
        .iter()
        .find(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains("You are CodeBuddy Code."))
        })
        .expect("CodeBuddy system[0] must be relocated into messages[0]");
    assert!(
        relocated.get("cache_control").is_none(),
        "Scheme A (#4195): relocated CodeBuddy system[0] must not emit a dead static m0 breakpoint in official_full mode"
    );

    // Genuine official CC boilerplate is still stripped in fixed official_full mode.
    let raw_cc = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "system": [{
            "type": "text",
            "text": "You are an interactive agent that helps users.\n# Tone and style\nBe concise.\n# Doing tasks\nVerify edits.",
            "cache_control": { "type": "ephemeral", "ttl": "1h" }
        }],
        "messages": [{"role": "user", "content": "Hello CC"}]
    }))
    .unwrap();
    let parsed_cc = AnthropicWireParser
        .parse_normalized(&raw_cc, &HeaderMap::new())
        .unwrap();
    let out_cc = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed_cc)),
            &ctx,
            &CcNativeBuildOptions::default(),
        )
        .unwrap();
    let cc_msg0_text: String = out_cc.payload.messages[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !cc_msg0_text.contains("# Doing tasks"),
        "genuine official CC boilerplate must remain stripped in fixed official_full mode"
    );
}

pub(super) fn cc_native_preserves_top_level_cache_control_budget_and_monotonic_ttl() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;

    // 1) Official CC 2.1.328+ automatic caching with top-level 1h cache_control survives on wire.
    let raw_auto = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "cache_control": { "type": "ephemeral", "ttl": "1h" },
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Turn 1", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]},
            {"role": "assistant", "content": [{"type": "text", "text": "Reply 1"}]},
            {"role": "user", "content": [{"type": "text", "text": "Turn 2", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]}
        ]
    }))
    .unwrap();
    let parsed_auto = AnthropicWireParser
        .parse_normalized(&raw_auto, &HeaderMap::new())
        .unwrap();
    assert!(
        parsed_auto.semantics.has_client_cache_marks,
        "top-level cache_control must set has_client_cache_marks"
    );

    let mut ctx_fixed = SlotContext::new(TargetChannel::CcNativeCrag, "slot-top-1");
    ctx_fixed.persona_preset = Some(CompactString::const_new("official_full"));
    ctx_fixed.fixed_official = true;
    let out_fixed = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed_auto.clone())),
            &ctx_fixed,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    let body_fixed = serde_json::to_value(&out_fixed.payload).unwrap();
    assert_eq!(
        body_fixed["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" }),
        "top-level cache_control must be preserved on CcNativeMessagesPayload"
    );
    // 2 gateway-injected system breakpoints + 2 caller message breakpoints + 1 top-level = 5 ->
    // evicted down to <= 4 (dropping injected system[3] first, preserving top-level).
    let count_bps = |v: &Value| -> usize {
        let t = v["tools"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|x| x.get("cache_control").is_some())
                    .count()
            })
            .unwrap_or(0);
        let s = v["system"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|x| x.get("cache_control").is_some())
                    .count()
            })
            .unwrap_or(0);
        let m: usize = v["messages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|msg| {
                        msg["content"]
                            .as_array()
                            .map(|bs| {
                                bs.iter()
                                    .filter(|b| b.get("cache_control").is_some())
                                    .count()
                            })
                            .unwrap_or(0)
                    })
                    .sum()
            })
            .unwrap_or(0);
        let r = usize::from(v.get("cache_control").is_some_and(Value::is_object));
        t + s + m + r
    };
    assert!(
        count_bps(&body_fixed) <= 4,
        "total breakpoints including top-level must never exceed 4: {body_fixed}"
    );
    assert!(
        body_fixed["system"][3].get("cache_control").is_none(),
        "dynamic injected system[3] should be evicted first to stay within <= 4"
    );

    // 2) Single-turn with top-level omitted TTL does NOT stamp a duplicate rolling message breakpoint,
    //    and fills TTL from `opts.cache_ttl`.
    let raw_omitted = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 512,
        "cache_control": { "type": "ephemeral" },
        "messages": [{"role": "user", "content": "Hello"}]
    }))
    .unwrap();
    let parsed_omitted = AnthropicWireParser
        .parse_normalized(&raw_omitted, &HeaderMap::new())
        .unwrap();
    let out_omitted = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed_omitted)),
            &ctx_fixed,
            &CcNativeBuildOptions {
                cache_ttl: Some(CacheTtl::FiveMin),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_omitted.payload.cache_control,
        Some(json!({ "type": "ephemeral", "ttl": "5m" }))
    );
    let msg_bps: usize = out_omitted
        .payload
        .messages
        .iter()
        .map(|m| {
            m["content"]
                .as_array()
                .map(|bs| {
                    bs.iter()
                        .filter(|b| b.get("cache_control").is_some())
                        .count()
                })
                .unwrap_or(0)
        })
        .sum();
    assert_eq!(
        msg_bps, 0,
        "rolling breakpoint #3 must not duplicate top-level automatic cache_control"
    );

    // 3) Sticky-rejected `extended-cache-ttl-2025-04-11` (`!allow_extended_ttl`) downgrades
    //    top-level 1h -> 5m so upstream never 400s.
    let mut rej_ctx = ctx_fixed.clone();
    rej_ctx
        .sticky_rejected_betas
        .push("extended-cache-ttl-2025-04-11".to_owned());
    let out_rej = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed_auto)),
            &rej_ctx,
            &CcNativeBuildOptions {
                cache_ttl: Some(CacheTtl::OneHour),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_rej.payload.cache_control,
        Some(json!({ "type": "ephemeral", "ttl": "5m" })),
        "sticky-rejected extended-cache-ttl beta must downgrade top-level 1h to 5m"
    );
    assert_eq!(
        out_rej
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("cache_ttl"))
            .and_then(Value::as_str),
        Some("5m")
    );

    // 4) Monotonic TTL: explicit 5m message breakpoint before top-level 1h downgrades top-level to 5m.
    let mut mono_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    let mut msg_5m = FlatItem::user_text(0, "Earlier 5m block");
    msg_5m.cache_ttl = Some(CacheTtl::FiveMin);
    mono_req.items.push(msg_5m);
    mono_req.passthrough.extra_fields.insert(
        "cache_control".to_owned(),
        json!({ "type": "ephemeral", "ttl": "1h" }),
    );
    mono_req.after_parse();
    let out_mono = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(mono_req)),
            &ctx_fixed,
            &CcNativeBuildOptions {
                cache_ttl: Some(CacheTtl::OneHour),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_mono.payload.cache_control,
        Some(json!({ "type": "ephemeral", "ttl": "5m" })),
        "top-level 1h after 5m block must be downgraded to 5m for monotonic TTL"
    );
}

pub(super) fn cc_native_rolling_cache_uses_model_and_candidate_prefix() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let build = |body: &Value, preset: &str, emit_fixed_system_on_crag| {
        let mut parsed = AnthropicWireParser
            .parse(body.to_string().as_bytes(), &HeaderMap::new())
            .unwrap();
        parsed.after_parse();
        let draft = AttemptDraft::from_shared(Arc::new(parsed));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-prefix");
        ctx.persona_preset = Some(CompactString::new(preset));
        ctx.fixed_official = preset == "official";
        CcNativeBuilder
            .fill_with_options(
                &draft,
                &ctx,
                &CcNativeBuildOptions {
                    emit_fixed_system_on_crag,
                    prompt_sections: (preset == "official").then(CcPromptSectionsConfig::default),
                    ..Default::default()
                },
            )
            .unwrap()
            .payload
    };
    let messages = json!([
        {"role": "user", "content": "Hi"},
        {"role": "assistant", "content": "Hello"},
        {"role": "user", "content": "Hi again"}
    ]);
    let long_prefix = "A fox ran by the old oak and hid. ".repeat(64);
    let mut body = json!({"model": "claude-sonnet-5-5", "max_tokens": 64, "messages": messages});
    let tail_mark = |p: CcNativeMessagesPayload| {
        p.messages.last().unwrap()["content"][0]["cache_control"].clone()
    };

    for model in ["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"] {
        body["model"] = json!(model);
        body["messages"][0]["content"] = json!("Hi");
        assert!(
            tail_mark(build(&body, "official", true)).is_null(),
            "{model}"
        );
        assert!(
            tail_mark(build(&body, "official", false)).is_null(),
            "{model}"
        );

        body["messages"][0]["content"] = json!(long_prefix);
        assert_eq!(
            tail_mark(build(&body, "official", true))["ttl"],
            "1h",
            "{model}"
        );
        assert_eq!(
            tail_mark(build(&body, "official", false))["ttl"],
            "1h",
            "{model}"
        );
    }
    body["model"] = json!("claude-sonnet-5");
    assert!(tail_mark(build(&body, "official", true)).is_null());

    body["model"] = json!("claude-haiku-5-5");
    body["messages"] = json!([{"role": "user", "content": "Hi"}]);
    body["tools"] = json!([{
        "name": "read_notes", "description": long_prefix,
        "input_schema": {"type": "object"}
    }]);
    assert_eq!(tail_mark(build(&body, "official", true))["ttl"], "1h");

    body.as_object_mut().unwrap().remove("tools");
    body["system"] = json!(long_prefix);
    assert_eq!(tail_mark(build(&body, "custom", true))["ttl"], "1h");

    body.as_object_mut().unwrap().remove("system");
    body["messages"][0]["content"] = json!([
        {"type": "text", "text": "Hi", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
        {"type": "text", "text": "again"}
    ]);
    let payload = build(&body, "official", true);
    for block in payload.messages[0]["content"].as_array().unwrap() {
        assert_eq!(block["cache_control"]["ttl"], "5m");
    }
}

pub(super) fn cc_native_rolling_cache_ignores_blocks_after_the_candidate() {
    let messages = [json!({"content": [
        {"type": "text", "text": "Hi"},
        {"type": "thinking", "thinking": "Not in the cached prefix. ".repeat(200)}
    ]})];
    assert!(!rolling_prefix_reaches_cache_minimum(
        &[],
        &[],
        &messages,
        0,
        512
    ));
    assert!(rolling_prefix_reaches_cache_minimum(
        &[],
        &[],
        &messages,
        1,
        512
    ));
}

pub(super) fn cc_native_cache_breakpoints_none_emits_zero_gateway_breakpoints_and_none_envelope() {
    // dofastted/vm2api#4129: zero-signal third-party request on a CRAG slot advertising
    // `request_cache_ttl_none` -> no gateway rolling / fixed-system breakpoints and
    // envelope `cache_ttl: "none"` (+ `preserve_cache_breakpoints: true`).
    let build = |none: bool, emit_fixed: bool, multi_turn: bool| {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.items
            .push(FlatItem::user_text(0, "The sky is blue. ".repeat(600)));
        if multi_turn {
            req.items.push(FlatItem::assistant_text(1, "OK"));
            req.items
                .push(FlatItem::user_text(2, "Reply with OK again."));
        }
        req.after_parse();
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-4129");
        ctx.persona_preset = Some(CompactString::const_new("official_full"));
        ctx.fixed_official = true;
        CcNativeBuilder::new()
            .fill_with_options(
                &AttemptDraft::from_shared(Arc::new(req)),
                &ctx,
                &CcNativeBuildOptions {
                    emit_fixed_system_on_crag: emit_fixed,
                    cache_ttl: Some(CacheTtl::OneHour),
                    cache_breakpoints_none: none,
                    ..CcNativeBuildOptions::default()
                },
            )
            .unwrap()
    };
    for emit_fixed in [false, true] {
        for multi_turn in [false, true] {
            let baseline = build(false, emit_fixed, multi_turn);
            let baseline_json = serde_json::to_value(&baseline.payload).unwrap();
            // Turn 1 with CRAG-delegated `system` defers breakpoint #3 to CRAG's
            // `# Environment` rebuild, so the gateway stamps nothing there by design.
            if emit_fixed || multi_turn {
                assert!(
                    count_cache_control(&baseline_json) > 0,
                    "default behavior must keep gateway breakpoints (emit_fixed={emit_fixed}, multi_turn={multi_turn})"
                );
            }
            let env = baseline.transport_envelope.as_ref().unwrap();
            assert_eq!(env["cache_ttl"], "1h");

            let none = build(true, emit_fixed, multi_turn);
            let none_json = serde_json::to_value(&none.payload).unwrap();
            assert_eq!(
                count_cache_control(&none_json),
                0,
                "cache_breakpoints_none must emit zero cache_control (emit_fixed={emit_fixed}, multi_turn={multi_turn}): {none_json}"
            );
            let env = none.transport_envelope.as_ref().unwrap();
            assert_eq!(env["cache_ttl"], "none");
            assert_eq!(env["preserve_cache_breakpoints"], true);
        }
    }
}

pub(super) fn cc_native_honors_resolved_cache_ttl_five_min_across_system_messages_and_envelope() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    req.items.push(FlatItem::user_text(0, "Short cache please"));
    req.after_parse();

    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-ttl-5m");
    ctx.persona_preset = Some(CompactString::const_new("official_full"));
    ctx.fixed_official = true;

    let out_5m = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(req)),
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                cache_ttl: Some(CacheTtl::FiveMin),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    let sys = out_5m.payload.system.as_ref().unwrap();
    assert_eq!(
        sys[2]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" })
    );
    assert_eq!(
        sys[3]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" })
    );
    assert!(
        sys[2]["cache_control"].get("scope").is_none(),
        "5m breakpoint must never carry scope: global"
    );
    assert_eq!(
        out_5m.payload.messages[0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" })
    );
    assert_eq!(
        out_5m
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("cache_ttl"))
            .and_then(Value::as_str),
        Some("5m")
    );

    // Prod `CcNativeShm` (`emit_fixed_system_on_crag: false`, so `system_blocks` is `None`):
    // inbound `1h` breakpoints on tools, user messages, and opaque blocks MUST ALL downgrade
    // to `5m` (and strip `scope`) when `cache_ttl: Some(FiveMin)` so CRAG's injected `5m`
    // system prefix never creates `system(5m) -> tools/messages(1h)` HTTP 400!
    let mut shm_req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    shm_req.tools.push(FlatToolDef {
        name: "read_file".to_owned(),
        description: Some("Read a file".to_owned()),
        input_schema: json!({"type": "object", "properties": {}}),
        strict: None,
        defer_loading: false,
        eager_input_streaming: None,
        cache_ttl: Some(CacheTtl::OneHour),
        cache_scope: None,
        custom_tool: false,
        namespace: None,
        namespace_raw_name: None,
        namespace_description: None,
        server_tool_type: None,
        raw_server_spec: None,
    });
    let mut user_1h = FlatItem::user_text(0, "Inspect repo");
    user_1h.cache_ttl = Some(CacheTtl::OneHour);
    shm_req.items.push(user_1h);
    shm_req.items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Thinking {
            text: None,
            signature: None,
            sealed: Some(SealedBlob::Opaque {
                proto: VendorProto::Anthropic,
                payload: json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_5m_cap",
                    "name": "web_search",
                    "input": { "query": "cache" },
                    "cache_control": { "type": "ephemeral", "ttl": "1h", "scope": "global" }
                }),
            }),
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });
    shm_req.after_parse();

    let mut shm_ctx = SlotContext::new(TargetChannel::CcNativeShm, "slot-shm-5m");
    shm_ctx.persona_preset = Some(CompactString::const_new("official_full"));
    shm_ctx.fixed_official = true;

    let out_shm = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(shm_req)),
            &shm_ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: false,
                cache_ttl: Some(CacheTtl::FiveMin),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert!(out_shm.payload.system.is_none());
    // With `official_full` (`reserved_gateway_system_breakpoints = 2`), wire budget is
    // `4 - 2 = 2`: `tools[0]` is evicted while both message breakpoints survive and downgrade
    // `1h -> 5m` (stripping `scope`).
    assert!(
        out_shm.payload.tools.as_ref().unwrap()[0]
            .get("cache_control")
            .is_none(),
        "tools[0] evicted so wire(2) + CRAG reserved system(2) <= 4"
    );
    assert_eq!(
        out_shm.payload.messages[0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" })
    );
    let opaque_cc = &out_shm.payload.messages[1]["content"][0]["cache_control"];
    assert_eq!(opaque_cc, &json!({ "type": "ephemeral", "ttl": "5m" }));
    assert!(opaque_cc.get("scope").is_none());
    assert_eq!(
        out_shm
            .transport_envelope
            .as_ref()
            .and_then(|e| e.get("cache_ttl"))
            .and_then(Value::as_str),
        Some("5m")
    );

    // When total wire breakpoints fit within `4 - reserved(2) = 2`, `tools[0]` 1h also
    // survives and downgrades to `5m` on `CcNativeShm`.
    let mut shm_req_tools = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "claude-sonnet-4-6",
        false,
    ));
    shm_req_tools.tools.push(FlatToolDef {
        custom_tool: false,
        name: "read_file".to_owned(),
        description: Some("Read a file".to_owned()),
        input_schema: json!({"type": "object", "properties": {}}),
        strict: None,
        defer_loading: false,
        eager_input_streaming: None,
        cache_ttl: Some(CacheTtl::OneHour),
        cache_scope: None,
        server_tool_type: None,
        raw_server_spec: None,
        namespace: None,
        namespace_description: None,
        namespace_raw_name: None,
    });
    shm_req_tools
        .items
        .push(FlatItem::user_text(0, "Inspect repo"));
    shm_req_tools.after_parse();
    let out_shm_tools = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(shm_req_tools)),
            &shm_ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: false,
                cache_ttl: Some(CacheTtl::FiveMin),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_shm_tools.payload.tools.as_ref().unwrap()[0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" })
    );
}

pub(super) fn cc_native_omitted_ttl_ephemeral_inherits_default_ttl_without_5m_cascade() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 128000,
        "stream": true,
        "system": [
            {"type": "text", "text": CC_CLI_IDENTITY},
            {"type": "text", "text": "Custom team rule.", "cache_control": {"type": "ephemeral"}}
        ],
        "tools": [
            {"name": "Read", "description": "Read", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}
        ],
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "Please inspect src/main.rs", "cache_control": {"type": "ephemeral"}}
                ]
            }
        ]
    }))
    .unwrap();
    let parsed = AnthropicWireParser
        .parse_normalized(&raw, &HeaderMap::new())
        .unwrap();
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-omitted-ttl");
    ctx.persona_preset = Some(CompactString::const_new("official"));
    ctx.fixed_official = true;

    // 1) Default 1h: bare `{"type":"ephemeral"}` on tools/system/messages inherits `1h`
    //    and does NOT cascade `5m` onto subsequent `messages[1]` breakpoints!
    let out_1h = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed.clone())),
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                cache_ttl: Some(CacheTtl::OneHour),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_1h.payload.tools.as_ref().unwrap()[0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" })
    );
    let msg0_ccs: Vec<&Value> = out_1h.payload.messages[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b.get("cache_control"))
        .collect();
    assert!(
        !msg0_ccs.is_empty() && msg0_ccs.iter().all(|cc| cc["ttl"] == "1h"),
        "bare ephemeral in messages[0] must inherit 1h, got: {msg0_ccs:?}"
    );
    if let Some(m1) = out_1h.payload.messages.get(1) {
        for b in m1["content"].as_array().into_iter().flatten() {
            if let Some(cc) = b.get("cache_control") {
                assert_eq!(
                    cc["ttl"], "1h",
                    "messages[1] must stay 1h without 5m cascade"
                );
            }
        }
    }

    // 2) Default 5m: bare `{"type":"ephemeral"}` inherits `5m`.
    let out_5m = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed)),
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                cache_ttl: Some(CacheTtl::FiveMin),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_5m.payload.tools.as_ref().unwrap()[0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" })
    );
    for b in out_5m.payload.messages[0]["content"].as_array().unwrap() {
        if let Some(cc) = b.get("cache_control") {
            assert_eq!(cc["ttl"], "5m");
        }
    }

    // 3) Explicit caller `"ttl": "5m"` is still respected as `5m`.
    let raw_explicit_5m = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 128000,
        "stream": true,
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "Explicit 5m", "cache_control": {"type": "ephemeral", "ttl": "5m"}}
                ]
            }
        ]
    }))
    .unwrap();
    let parsed_5m = AnthropicWireParser
        .parse_normalized(&raw_explicit_5m, &HeaderMap::new())
        .unwrap();
    let out_explicit_5m = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed_5m)),
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                cache_ttl: Some(CacheTtl::OneHour),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    let explicit_cc = out_explicit_5m.payload.messages[0]["content"][0]["cache_control"].clone();
    assert_eq!(explicit_cc, json!({ "type": "ephemeral", "ttl": "5m" }));
}

pub(super) fn issue_4195_cache_breakpoint_conservation_exact_shape_and_prefix_stability() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let make_ctx = || {
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-4195");
        ctx.persona_preset = Some(CompactString::const_new("official_full"));
        ctx.fixed_official = true;
        ctx
    };

    let build_turn = |body: &Value, emit_fixed: bool| {
        let mut parsed = AnthropicWireParser
            .parse(body.to_string().as_bytes(), &HeaderMap::new())
            .unwrap();
        parsed.after_parse();
        CcNativeBuilder::new()
            .fill_with_options(
                &AttemptDraft::from_shared(Arc::new(parsed)),
                &make_ctx(),
                &CcNativeBuildOptions {
                    emit_fixed_system_on_crag: emit_fixed,
                    cache_ttl: Some(CacheTtl::OneHour),
                    ..CcNativeBuildOptions::default()
                },
            )
            .unwrap()
    };

    // Turn k: Issue #4195 exact shape — `official_full`, `system[0]` with `1h` `cache_control`,
    // multi-turn `user -> assistant(tool_use) -> user(tool_result)` + trailing `role: "system"`
    // volatile `<total_tokens>14649768 tokens left</total_tokens>` carrying `cache_control`.
    let turn_k_body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 4096,
        "system": [{
            "type": "text",
            "text": "Custom coding harness instructions for repo workspace.",
            "cache_control": { "type": "ephemeral", "ttl": "1h" }
        }],
        "tools": [{
            "name": "read_file",
            "description": "Read a workspace file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
        }],
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Inspect Cargo.toml" }] },
            {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_k1",
                    "name": "read_file",
                    "input": { "path": "Cargo.toml" }
                }]
            },
            {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_k1",
                    "content": "[workspace]\nmembers = [\"crates/*\"]"
                }]
            },
            {
                "role": "system",
                "content": [{
                    "type": "text",
                    "text": "<total_tokens>14649768 tokens left</total_tokens>",
                    "cache_control": { "type": "ephemeral" }
                }]
            }
        ]
    });

    for emit_fixed in [false, true] {
        let out_k = build_turn(&turn_k_body, emit_fixed);
        let serialized_msgs = serde_json::to_string(&out_k.payload.messages).unwrap();
        assert!(
            !serialized_msgs.contains("<total_tokens>"),
            "volatile <total_tokens> reminder must be stripped (emit_fixed={emit_fixed})"
        );
        assert_eq!(out_k.payload.messages.len(), 3);

        // Invariant 1 (Scheme A): `messages[0]` relocated `system[0]` MUST NOT hold a static breakpoint.
        let msg0_blocks = out_k.payload.messages[0]["content"].as_array().unwrap();
        assert!(
            msg0_blocks.iter().all(|b| b.get("cache_control").is_none()),
            "messages[0] must not have a static system breakpoint (emit_fixed={emit_fixed}): {msg0_blocks:?}"
        );

        // Invariant 2 (Backward Carry-Over): `tool_result` receives the carried breakpoint.
        let tr_block = &out_k.payload.messages[2]["content"][0];
        assert_eq!(tr_block["type"], "tool_result");
        assert_eq!(
            tr_block["cache_control"],
            json!({ "type": "ephemeral", "ttl": "1h" }),
            "tool_result must receive carried breakpoint with monotonic 1h TTL (emit_fixed={emit_fixed})"
        );

        // Budget accounting: total wire breakpoints + reserved CRAG system breakpoints <= 4.
        let sys_bps = out_k
            .payload
            .system
            .as_ref()
            .map(|s| {
                s.iter()
                    .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
                    .count()
            })
            .unwrap_or(0);
        let reserved = if emit_fixed { 0 } else { 2 };
        let msg_bps: usize = out_k
            .payload
            .messages
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
            .count();
        assert!(
            sys_bps + msg_bps + reserved <= 4,
            "total breakpoints including reserved system must stay <= 4 (sys={sys_bps}, msg={msg_bps}, reserved={reserved})"
        );
    }

    // Turn k+1: conversation continues with a second tool round + decremented `<total_tokens>`.
    // Prefix up to `tool_result_k` (excluding the rolling `cache_control` that moved to Turn k+1 tail)
    // must match Turn k byte-for-byte!
    let turn_k1_body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 4096,
        "system": [{
            "type": "text",
            "text": "Custom coding harness instructions for repo workspace.",
            "cache_control": { "type": "ephemeral", "ttl": "1h" }
        }],
        "tools": [{
            "name": "read_file",
            "description": "Read a workspace file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
        }],
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Inspect Cargo.toml" }] },
            {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_k1",
                    "name": "read_file",
                    "input": { "path": "Cargo.toml" }
                }]
            },
            {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_k1",
                    "content": "[workspace]\nmembers = [\"crates/*\"]"
                }]
            },
            {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_k2",
                    "name": "read_file",
                    "input": { "path": "crates/gateway-platform/Cargo.toml" }
                }]
            },
            {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_k2",
                    "content": "[package]\nname = \"gateway-platform\""
                }]
            },
            {
                "role": "system",
                "content": [{
                    "type": "text",
                    "text": "<total_tokens>14641200 tokens left</total_tokens>",
                    "cache_control": { "type": "ephemeral" }
                }]
            }
        ]
    });

    let out_k = build_turn(&turn_k_body, true);
    let out_k1 = build_turn(&turn_k1_body, true);
    assert_eq!(out_k.payload.system, out_k1.payload.system);
    assert_eq!(out_k.payload.tools, out_k1.payload.tools);

    let strip_cc = |msgs: &[Value]| -> Vec<Value> {
        msgs.iter()
            .map(|m| {
                let mut cloned = m.clone();
                clear_message_cache_controls(&mut cloned);
                cloned
            })
            .collect()
    };
    assert_eq!(
        serde_json::to_string(&strip_cc(&out_k.payload.messages[..3])).unwrap(),
        serde_json::to_string(&strip_cc(&out_k1.payload.messages[..3])).unwrap(),
        "Turn k cached prefix up to tool_result_k must match Turn k+1 history byte-for-byte"
    );
    assert_eq!(
        out_k1.payload.messages[4]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" }),
        "Turn k+1 tail tool_result must receive the carried rolling breakpoint"
    );
}

pub(super) fn issue_4195_carried_breakpoint_skips_preceding_thinking_only_turn() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 4096,
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Analyze memory layout." }] },
            {
                "role": "assistant",
                "content": [{
                    "type": "thinking",
                    "thinking": "Evaluating cache alignment...",
                    "signature": "sig_thinking_only_valid_1234567890123456"
                }]
            },
            {
                "role": "system",
                "content": [{
                    "type": "text",
                    "text": "<total_tokens>998877 tokens left</total_tokens>",
                    "cache_control": { "type": "ephemeral", "ttl": "5m" }
                }]
            },
            { "role": "user", "content": [{ "type": "text", "text": "Continue with next step." }] }
        ]
    }))
    .unwrap();

    let mut parsed = AnthropicWireParser.parse(&raw, &HeaderMap::new()).unwrap();
    parsed.after_parse();
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-4195-think");
    ctx.persona_preset = Some(CompactString::const_new("official_full"));
    ctx.fixed_official = true;

    let out = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed)),
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: false,
                cache_ttl: Some(CacheTtl::OneHour),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();

    assert_eq!(out.payload.messages.len(), 3);
    let serialized = serde_json::to_string(&out.payload.messages).unwrap();
    assert!(!serialized.contains("<total_tokens>"));
    // Assistant thinking-only block must NEVER carry `cache_control`.
    let assistant_blocks = out.payload.messages[1]["content"].as_array().unwrap();
    assert_eq!(assistant_blocks[0]["type"], "thinking");
    assert!(
        assistant_blocks[0].get("cache_control").is_none(),
        "thinking block must never receive cache_control"
    );
    // Carried 5m breakpoint skips the thinking-only assistant turn and lands on user[0].
    assert_eq!(
        out.payload.messages[0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" }),
        "carried breakpoint must skip preceding thinking-only turn onto previous cacheable block"
    );
    // Trailing user[2] gets monotonic 5m rolling breakpoint (never 1h after 5m).
    assert_eq!(
        out.payload.messages[2]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "5m" }),
        "trailing user turn must keep monotonic 5m TTL after carried 5m breakpoint"
    );
}

pub(super) fn issue_4195_budget_full_multi_turn_tail_protection_evicts_stale_markers() {
    use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};

    // Earlier tool + head messages fill the wire budget (`tools[0]` + `messages[0]` + `messages[2]`),
    // leaving the active multi-turn tail (`messages[4]`) without any breakpoint.
    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 4096,
        "tools": [{
            "name": "bash",
            "description": "Run shell command",
            "input_schema": { "type": "object", "properties": {} },
            "cache_control": { "type": "ephemeral", "ttl": "1h" }
        }],
        "messages": [
            {
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "Turn 1 prompt",
                    "cache_control": { "type": "ephemeral", "ttl": "1h" }
                }]
            },
            { "role": "assistant", "content": [{ "type": "text", "text": "Turn 1 reply" }] },
            {
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "Turn 2 prompt",
                    "cache_control": { "type": "ephemeral", "ttl": "1h" }
                }]
            },
            { "role": "assistant", "content": [{ "type": "text", "text": "Turn 2 reply" }] },
            { "role": "user", "content": [{ "type": "text", "text": "Turn 3 latest prompt" }] }
        ]
    }))
    .unwrap();

    let mut parsed = AnthropicWireParser.parse(&raw, &HeaderMap::new()).unwrap();
    parsed.after_parse();
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-4195-tail");
    ctx.persona_preset = Some(CompactString::const_new("official_full"));
    ctx.fixed_official = true;

    // 1. Slim CRAG (`system.is_none()`, `reserved = 2`): wire ceiling is `4 - 2 = 2`.
    //    Tail (`messages[4]`) MUST be stamped, and stale head/tool markers evicted!
    let out_slim = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed.clone())),
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: false,
                cache_ttl: Some(CacheTtl::OneHour),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_slim.payload.messages[4]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" }),
        "multi-turn tail must receive rolling breakpoint even when earlier markers filled budget"
    );
    let slim_tool_bps = out_slim
        .payload
        .tools
        .as_ref()
        .unwrap()
        .iter()
        .filter(|t| t.get("cache_control").is_some_and(Value::is_object))
        .count();
    let slim_msg_bps: usize = out_slim
        .payload
        .messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
        .count();
    assert!(
        slim_tool_bps + slim_msg_bps <= 2,
        "slim CRAG payload must stay <= 4 - reserved(2) = 2 (tools={slim_tool_bps}, msgs={slim_msg_bps})"
    );
    assert!(
        out_slim.payload.messages[0]["content"][0]
            .get("cache_control")
            .is_none(),
        "stale messages[0] marker must be evicted before active tail"
    );

    // 2. Fixed system (`emit_fixed_system_on_crag: true`, `reserved = 0`): total ceiling is 4.
    //    Tail (`messages[4]`) MUST be stamped and total breakpoints across tools+system+messages <= 4.
    let out_fixed = CcNativeBuilder::new()
        .fill_with_options(
            &AttemptDraft::from_shared(Arc::new(parsed)),
            &ctx,
            &CcNativeBuildOptions {
                emit_fixed_system_on_crag: true,
                cache_ttl: Some(CacheTtl::OneHour),
                ..CcNativeBuildOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        out_fixed.payload.messages[4]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" }),
        "fixed-system multi-turn tail must receive rolling breakpoint even when budget was full"
    );
    let fixed_total = out_fixed
        .payload
        .tools
        .as_ref()
        .unwrap()
        .iter()
        .filter(|t| t.get("cache_control").is_some_and(Value::is_object))
        .count()
        + out_fixed
            .payload
            .system
            .as_ref()
            .unwrap()
            .iter()
            .filter(|s| s.get("cache_control").is_some_and(Value::is_object))
            .count()
        + out_fixed
            .payload
            .messages
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
            .count();
    assert!(
        fixed_total <= 4,
        "fixed-system total breakpoints must stay <= 4, got {fixed_total}"
    );
}
