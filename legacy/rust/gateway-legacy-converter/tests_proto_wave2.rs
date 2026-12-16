//! ARCHIVED — NOT COMPILED. Retired Wave-2 unit & golden tests from
//! `crates/gateway/gateway-proto/src/tests.rs` (baseline `origin/dev` `e0c1f9774`).
//! Covers the 4 whole Wave-2 tests (`prepare_anthropic_body`, top-level governance /
//! `format_spec_stripped_header`, `#3084` global cache scope stripping, `#3231` foreign
//! thinking assistant reanchoring) plus the retired Wave-2 DOM assertions split from 9
//! mixed tests whose active IR/shared-helper assertions remain in `gateway-proto/src/tests.rs`.
//! See `README.md` in this directory.

use bytes::Bytes;
use gateway_proto::*;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
// --- Split from mixed test #1: verify_official_cc_with_fp3_cch_and_strict_passthrough_byte_preservation ---

#[test]
fn wave2_strict_passthrough_prepare_anthropic_body_byte_preservation() {
    let session_id = "11111111-2222-4333-8444-555555555555";
    let device_id = "a".repeat(64);
    let user_text = "Hello world, please check my Rust gateway implementation!";
    let fp3 = compute_fingerprint_from_text_utf16(user_text, "2.1.321");

    // Construct raw JSON with placeholder cch=00000, compute real XXH64 cch, then seal it!
    let placeholder_raw = format!(
        r#"{{"model":"claude-sonnet-4-6","max_tokens":1024,"stream":true,"metadata":{{"user_id":"user_{device_id}_account__session_{session_id}"}},"system":[{{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.321.{fp3}; cc_entrypoint=cli; cch=00000;"}},{{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."}}],"tools":[{{"name":"Bash","input_schema":{{"type":"object"}}}},{{"name":"Read","input_schema":{{"type":"object"}}}},{{"name":"Edit","input_schema":{{"type":"object"}}}}],"messages":[{{"role":"user","content":"{user_text}"}}]}}"#
    );
    let projected = project_billing_fields(&placeholder_raw);
    let real_cch = compute_claude_code_cch(projected.as_bytes());
    let sealed_raw = placeholder_raw.replace("cch=00000;", &format!("cch={real_cch};"));
    let raw_bytes = Bytes::from(sealed_raw);


    let inbound = parse_anthropic_inbound(raw_bytes.clone()).unwrap();

    // strictPassthrough must return exact untouched raw_body_bytes with mutated == false!
    let prep = prepare_anthropic_body(
        &inbound,
        &AnthropicBodyPrepOptions {
            strict_passthrough: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!prep.mutated);
    assert_eq!(prep.body_bytes, raw_bytes);
}
// --- Split from mixed test #2: strict_anthropic_outbound_rectifies_undeclared_tool_references ---

#[test]
fn strict_anthropic_outbound_rectifies_undeclared_tool_references() {
    use serde_json::Value;
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/fixtures/anthropic-tool-references-golden.json"
    ))
    .unwrap();
    let raw = Bytes::from(fixture["input"].to_string());
    let opts = AnthropicBodyPrepOptions {
        strict_passthrough: true,
        ..Default::default()
    };
    let inbound = parse_anthropic_inbound(raw).unwrap();
    let prepared = prepare_anthropic_body(&inbound, &opts).unwrap();
    let outbound: Value = serde_json::from_slice(&prepared.body_bytes).unwrap();
    assert_eq!(outbound["messages"], fixture["expected_messages"]);
    assert_eq!(outbound["tools"], fixture["input"]["tools"]);
    assert!(prepared.mutated);

    let clean = parse_anthropic_inbound(prepared.body_bytes.clone()).unwrap();
    let unchanged = prepare_anthropic_body(&clean, &opts).unwrap();
    assert_eq!(unchanged.body_bytes.as_ptr(), prepared.body_bytes.as_ptr());
    assert!(!unchanged.mutated);
}
// --- Whole retired test #1 ---

#[test]
fn body_prep_transforms_tools_eager_streaming_cache_breakpoints_and_thinking() {
    let foreign_sig = "sig_foreign_account_1234567890abcdef1234567890";
    let own_sig = "sig_own_account_1234567890abcdef1234567890";
    let foreign_blk = json!({"type": "thinking", "thinking": "secret", "signature": foreign_sig});
    let own_blk = json!({"type": "thinking", "thinking": "mine", "signature": own_sig});
    let foreign_key = thinking_signature_key(&foreign_blk).unwrap();
    let own_key = thinking_signature_key(&own_blk).unwrap();

    let mut owners = HashMap::new();
    owners.insert(foreign_key, "acct-A".to_owned());
    owners.insert(own_key, "acct-B".to_owned());

    let raw = Bytes::from(
        json!({
            "model": "claude-sonnet-4-6",
            "stream": true,
            "temperature": 0.4,
            "top_p": 0.9,
            "thinking": {"type": "adaptive"},
            "thread": "stale-thread-handle",
            "diagnostics": {"x": 1},
            "tools": [
                {"name": "my_custom_tool", "input_schema": {"type": "object"}},
                {"name": "opt_out_tool", "input_schema": {"type": "object"}, "eager_input_streaming": false},
                {"type": "web_search_20250305", "name": "web_search"}
            ],
            "tool_choice": {"type": "tool", "name": "my_custom_tool"},
            "system": [
                {"type": "text", "text": "hello", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                {"type": "text", "text": "world", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "<system-reminder>\n# userEmail\nfoo@bar.com\n</system-reminder>\npath /var/shm-w1-abcdef12/file", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]},
                {"role": "assistant", "content": [
                    own_blk,
                    foreign_blk,
                    {"type": "tool_use", "id": "toolu_01ABCDefgh1234567890AB", "name": "my_custom_tool", "input": {}, "_kinAccountId": "acct-A", "extension": {"x": 1}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_01ABCDefgh1234567890AB", "content": "ok", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
                ]},
                {"role": "assistant", "content": [{"type": "text", "text": "done", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]},
                {"role": "user", "content": [{"type": "text", "text": "next", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]}
            ]
        })
        .to_string(),
    );
    let req = parse_anthropic_inbound(raw).unwrap();
    let prep = prepare_anthropic_body(
        &req,
        &AnthropicBodyPrepOptions {
            strict_passthrough: false,
            official: false,
            rewrite_tools: true,
            eager_tool_streaming: true,
            slot_switched: true,
            target_account_id: "acct-B".to_owned(),
            tool_id_seed: Some("seed-acct-B".to_owned()),
            cache_ttl: CacheTtl::OneHour,
            cache_breakpoints: Some(CacheBreakpointConfig::default()),
            cache_control_limit: 4,
            thinking_mode: CragForeignThinkingMode::ForeignOnly,
            convert_foreign_thinking_to_text: false,
            signature_owners: owners,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(prep.mutated);
    let out: serde_json::Value = serde_json::from_slice(&prep.body_bytes).unwrap();

    // Thread/diagnostics stripped on slot switch.
    assert!(out.get("thread").is_none());
    assert!(out.get("diagnostics").is_none());

    // Non-official tool names are rewritten to 3-segment mcp__ext__* with reverse map; eager_input_streaming respected.
    assert_eq!(out["tools"][0]["name"], "mcp__ext__my_custom_tool");
    assert_eq!(out["tools"][0]["eager_input_streaming"], true);
    assert_eq!(out["tools"][1]["name"], "mcp__ext__opt_out_tool");
    assert_eq!(out["tools"][1]["eager_input_streaming"], false);
    assert!(out["tools"][2].get("eager_input_streaming").is_none());
    assert_eq!(out["tool_choice"]["name"], "mcp__ext__my_custom_tool");
    assert_eq!(
        prep.tool_name_reverse
            .get("mcp__ext__my_custom_tool")
            .map(String::as_str),
        Some("my_custom_tool")
    );

    // Foreign thinking block dropped; own kept; open loop not hit because user turn followed.
    assert_eq!(prep.thinking_filtered.dropped, 1);
    assert_eq!(prep.thinking_filtered.kept, 1);

    // Sampling aligned with thinking (temperature=1, top_p removed).
    assert_eq!(out["temperature"], 1);
    assert!(out.get("top_p").is_none());

    // Internal leaks scrubbed (# userEmail & /shm-w1-...).
    let user0_text = out["messages"][0]["content"][0]["text"].as_str().unwrap();
    assert!(!user0_text.contains("foo@bar.com"));
    assert!(!user0_text.contains("shm-w1-"));
    assert!(user0_text.contains("/tmp"));

    // Tool IDs Feistel-mapped consistently between tool_use and tool_result, and _kinAccountId/extension stripped.
    let tu_block = &out["messages"][1]["content"][1];
    let tr_block = &out["messages"][2]["content"][0];
    let mapped_id = tu_block["id"].as_str().unwrap();
    assert_ne!(mapped_id, "toolu_01ABCDefgh1234567890AB");
    assert_eq!(tr_block["tool_use_id"].as_str(), Some(mapped_id));
    assert_eq!(
        unmap_tool_use_id_from_account("seed-acct-B", mapped_id),
        "toolu_01ABCDefgh1234567890AB"
    );
    assert!(tu_block.get("_kinAccountId").is_none());
    assert!(tu_block.get("extension").is_none());

    // Cache breakpoints <= 4 and no 5m -> 1h inversion.
    let mut bp_count = 0usize;
    let mut saw_5m = false;
    let check_cc = |v: &serde_json::Value, count: &mut usize, saw_5m: &mut bool| {
        if let Some(cc) = v.get("cache_control") {
            *count += 1;
            let ttl = cc.get("ttl").and_then(|t| t.as_str()).unwrap_or("5m");
            if *saw_5m {
                assert_ne!(ttl, "1h", "5m -> 1h TTL inversion must be repaired");
            }
            if ttl != "1h" {
                *saw_5m = true;
            }
        }
    };
    for t in out["tools"].as_array().unwrap() {
        check_cc(t, &mut bp_count, &mut saw_5m);
    }
    for s in out["system"].as_array().unwrap() {
        check_cc(s, &mut bp_count, &mut saw_5m);
    }
    for m in out["messages"].as_array().unwrap() {
        if let Some(arr) = m["content"].as_array() {
            for b in arr {
                check_cc(b, &mut bp_count, &mut saw_5m);
            }
        }
    }
    assert!(bp_count <= 4, "cache breakpoints exceeded 4: {bp_count}");
}
// --- Split from mixed test #3: node_golden_vectors_bit_exact_parity ---

#[test]
fn wave2_node_golden_vector_thinking_signature_key() {
    assert_eq!(
        thinking_signature_key(&json!({
            "type": "thinking",
            "signature": "sig_foreign_account_1234567890abcdef1234567890"
        }))
        .as_deref(),
        Some("30a9eb79b723d1d1a3b305151bb68770")
    );
}
// --- Split from mixed test #4: issue_3057_fixed_official_dedup_exemptions_and_persona_exclusion ---

#[test]
fn wave2_issue_3057_dedup_and_relocate_system_for_fixed_official() {
    // 3. Official dedup strips boilerplate (billing, identity, harness, official `# Environment`),
    //    preserves `# Environment Variables`, idempotently wraps `<system-reminder>` without double-wrap,
    //    preserves `cache_control`, and removes top-level `system`.
    let before = json!({
        "model": "claude-sonnet-4-6",
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.330.abc; cc_entrypoint=cli; cch=12345;"},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
            {"type": "text", "text": "You are an interactive agent that helps users with software engineering tasks."},
            {"type": "text", "text": "# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /workspace\n - Platform: linux"},
            {"type": "text", "text": "# Environment Variables\n- API_KEY: must be kept", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
            {"type": "text", "text": "<system-reminder>\nAlready wrapped MCP instruction\n</system-reminder>"},
            {"type": "text", "text": "Custom caller coding guideline"}
        ],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Hello"}]}
        ]
    });
    let mut after = before.clone();
    let res = dedup_and_relocate_system_for_fixed_official_in_place(&mut after, true);
    assert!(res.changed);
    assert!(res.moved);
    assert_eq!(res.blocks, 3);
    assert!(after.get("system").is_none());

    let user0_blocks = after["messages"][0]["content"].as_array().unwrap();
    assert_eq!(user0_blocks.len(), 4);
    assert_eq!(user0_blocks[0]["text"], "Hello");
    assert_eq!(
        user0_blocks[1]["text"],
        "<system-reminder>\n# Environment Variables\n- API_KEY: must be kept\n</system-reminder>"
    );
    assert_eq!(user0_blocks[1]["cache_control"]["ttl"], "1h");
    // Already wrapped block MUST NOT be double-wrapped!
    assert_eq!(
        user0_blocks[2]["text"],
        "<system-reminder>\nAlready wrapped MCP instruction\n</system-reminder>"
    );
    assert_eq!(
        user0_blocks[3]["text"],
        "<system-reminder>\nCustom caller coding guideline\n</system-reminder>"
    );
}
// --- Split from mixed test #5: crag_604_tool_search_tool_result_handles_top_level_and_nested_content_tool_references ---

#[test]
fn wave2_crag_604_rewrite_tool_names_mcp_tool_search_tool_result() {
    let mut body = json!({
        "model": "claude-sonnet-4-6",
        "tools": [
            {"name": "alpha_lookup", "input_schema": {"type": "object"}},
            {"name": "beta_search", "input_schema": {"type": "object"}}
        ],
        "messages": [
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_search_tool_result",
                        "tool_use_id": "srvtoolu_1",
                        "tool_references": [
                            {"type": "tool_reference", "tool_name": "alpha_lookup"}
                        ]
                    },
                    {
                        "type": "tool_search_tool_result",
                        "tool_use_id": "srvtoolu_2",
                        "content": {
                            "type": "tool_search_tool_search_result",
                            "tool_references": [
                                {"type": "tool_reference", "tool_name": "beta.search"}
                            ]
                        }
                    }
                ]
            }
        ]
    });

    let reverse = rewrite_tool_names_mcp_in_place(&mut body, false, true, false);
    assert_eq!(
        body["messages"][0]["content"][0]["tool_references"][0]["tool_name"],
        "mcp__ext__alpha_lookup"
    );
    assert_eq!(
        body["messages"][0]["content"][1]["content"]["tool_references"][0]["tool_name"],
        "mcp__ext__beta_search_2"
    );
    assert_eq!(
        reverse.get("mcp__ext__alpha_lookup").map(String::as_str),
        Some("alpha_lookup")
    );
    assert_eq!(
        reverse.get("mcp__ext__beta_search_2").map(String::as_str),
        Some("beta.search")
    );
}
// --- Split from mixed test #6: body_prep_verified_official_tool_passthrough_vs_third_party_mcp_rewrite ---

#[test]
fn wave2_body_prep_verified_official_tool_passthrough_vs_third_party_mcp_rewrite() {
    let custom_schema = json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "minLength": 1},
            "limit": {"type": "integer"}
        },
        "required": ["query"],
        "additionalProperties": false
    });
    let raw = Bytes::from(
        json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 1024,
            "tools": [
                {
                    "name": "FutureCcTool_2027",
                    "description": "new official tool not yet in builtin list",
                    "input_schema": custom_schema,
                    "allowed_callers": ["direct", "code_execution_20250825"],
                    "input_examples": [{"query": "rust"}],
                    "stray_unknown_tool_key": "must-strip"
                }
            ],
            "messages": [{"role": "user", "content": "hi"}]
        })
        .to_string(),
    );
    let req = parse_anthropic_inbound(raw).unwrap();

    // 1. Even on verified OfficialDirect / OfficialAuxiliary, non-official tools (not in the 69
    //    official CC 2.1.337 builtins and not 3-segment `mcp__*`) are bridged via `mcp__ext__*`
    //    while preserving `input_schema`, `allowed_callers`, `input_examples`, and dropping stray keys.
    //    Official CC 2.1.337 builtins (e.g. `Bash`, `Read`, `ToolSearch`) pass through untouched.
    for tier in [
        OfficialCcTier::OfficialDirect,
        OfficialCcTier::OfficialAuxiliary,
    ] {
        let prep = prepare_anthropic_body(
            &req,
            &AnthropicBodyPrepOptions {
                official: true,
                official_tier: Some(tier),
                rewrite_tools: true,
                cache_breakpoints: None,
                ..Default::default()
            },
        )
        .unwrap();
        let out: serde_json::Value = serde_json::from_slice(&prep.body_bytes).unwrap();
        assert_eq!(out["tools"][0]["name"], "mcp__ext__FutureCcTool_2027");
        assert_eq!(
            prep.tool_name_reverse
                .get("mcp__ext__FutureCcTool_2027")
                .map(String::as_str),
            Some("FutureCcTool_2027")
        );
        assert_eq!(out["tools"][0]["input_schema"], custom_schema);
        assert_eq!(
            out["tools"][0]["allowed_callers"],
            json!(["direct", "code_execution_20250825"])
        );
        assert_eq!(
            out["tools"][0]["input_examples"],
            json!([{"query": "rust"}])
        );
        assert!(out["tools"][0].get("stray_unknown_tool_key").is_none());
    }

    // 2. Third-party & unverified/proxied requests still rewrite non-builtin tools to mcp__*!
    for tier in [
        Some(OfficialCcTier::ThirdParty),
        Some(OfficialCcTier::OfficialProxied),
        None,
    ] {
        let prep = prepare_anthropic_body(
            &req,
            &AnthropicBodyPrepOptions {
                official: matches!(tier, Some(OfficialCcTier::OfficialProxied)),
                official_tier: tier,
                rewrite_tools: true,
                cache_breakpoints: None,
                ..Default::default()
            },
        )
        .unwrap();
        let out: serde_json::Value = serde_json::from_slice(&prep.body_bytes).unwrap();
        assert_eq!(out["tools"][0]["name"], "mcp__ext__FutureCcTool_2027");
        assert_eq!(
            prep.tool_name_reverse
                .get("mcp__ext__FutureCcTool_2027")
                .map(String::as_str),
            Some("FutureCcTool_2027")
        );
        assert_eq!(out["tools"][0]["input_schema"], custom_schema);
    }
}
// --- Split from mixed test #7: body_prep_tool_addition_and_tool_removal_rewrite_and_restore ---

#[test]
fn wave2_body_prep_tool_addition_and_tool_removal_rewrite() {
    let mut body = json!({
        "model": "claude-opus-5-5",
        "tool_choice": {"type": "tool", "name": "inline_lookup"},
        "messages": [
            {"role": "user", "content": "find docs"},
            {
                "role": "system",
                "content": [
                    {
                        "type": "tool_addition",
                        "tool": {
                            "type": "tool_definition",
                            "definition": {
                                "name": "inline_lookup",
                                "description": "inline tool",
                                "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
                            }
                        }
                    },
                    {
                        "type": "tool_addition",
                        "tool": {"type": "tool_reference", "name": "extra.ref.tool"}
                    },
                    {
                        "type": "tool_removal",
                        "tool": {"type": "tool_reference", "name": "inline_lookup"}
                    },
                    {
                        "type": "tool_removal",
                        "tool": {"type": "tool_reference", "name": "advisor"}
                    }
                ]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "inline_lookup", "input": {"q": "abc"}}
                ]
            }
        ]
    });

    let reverse = rewrite_tool_names_mcp_in_place(&mut body, false, true, false);
    assert_eq!(
        body["messages"][1]["content"][0]["tool"]["definition"]["name"],
        "mcp__ext__inline_lookup"
    );
    assert_eq!(
        body["messages"][1]["content"][1]["tool"]["name"],
        "mcp__ext__extra_ref_tool"
    );
    assert_eq!(
        body["messages"][1]["content"][2]["tool"]["name"],
        "mcp__ext__inline_lookup"
    );
    // Provider server tool `advisor` inside `tool_removal` must NOT be rewritten.
    assert_eq!(body["messages"][1]["content"][3]["tool"]["name"], "advisor");
    assert_eq!(body["tool_choice"]["name"], "mcp__ext__inline_lookup");
    assert_eq!(
        body["messages"][2]["content"][0]["name"],
        "mcp__ext__inline_lookup"
    );
    assert_eq!(
        reverse.get("mcp__ext__inline_lookup").map(String::as_str),
        Some("inline_lookup")
    );
    assert_eq!(
        reverse.get("mcp__ext__extra_ref_tool").map(String::as_str),
        Some("extra.ref.tool")
    );
}
// --- Whole retired test #2 ---

#[test]
fn body_prep_top_level_governance_provider_prefixes_and_atomic_beta_strip() {
    // 1. Unrepresentable field fails closed on BOTH normal and strict_passthrough without leaking value!
    let secret_val = "SECRET_UNREPRESENTABLE_VALUE_777";
    let unrep_req = parse_anthropic_inbound(Bytes::from(
        json!({
            "model": "claude-sonnet-5-5",
            "seed": secret_val,
            "messages": [{"role": "user", "content": "hi"}]
        })
        .to_string(),
    ))
    .unwrap();
    for strict in [false, true] {
        let err = prepare_anthropic_body(
            &unrep_req,
            &AnthropicBodyPrepOptions {
                strict_passthrough: strict,
                ..Default::default()
            },
        )
        .unwrap_err();
        match err {
            ProtoError::UnrepresentableField(ref field) => assert_eq!(field, "seed"),
            other => panic!("expected UnrepresentableField, got {other:?}"),
        }
        assert!(!err.to_string().contains(secret_val));
    }

    // 2. Top-level core + conditional preserved; silent_strip + unknown stripped & recorded;
    //    future dated server tools recognized via provider_tool_type_prefixes;
    //    sticky_rejected_betas atomically strips tool fields & conditional fields.
    let req = parse_anthropic_inbound(Bytes::from(
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1024,
            "metadata": {"user_id": "sess-1"},
            "store": true,
            "future_2_1_350_knob": {"enabled": true},
            "safeguards": [{"type": "dangerous_tool_use"}],
            "speed": "fast",
            "tools": [
                {
                    "name": "lookup",
                    "input_schema": {"type": "object", "properties": {"k": {"type": "string"}}},
                    "defer_loading": true,
                    "allowed_callers": ["direct"],
                    "input_examples": [{"k": "v"}],
                    "strict": true
                },
                {
                    "type": "web_search_20270101",
                    "name": "web_search"
                },
                {
                    "type": "advisor_20270501",
                    "name": "advisor",
                    "model": "claude-opus-5-5",
                    "defer_loading": true,
                    "input_schema": {"type": "object"}
                }
            ],
            "messages": [
                {"role": "user", "content": "hello"},
                {
                    "role": "system",
                    "content": [
                        {
                            "type": "tool_addition",
                            "tool": {
                                "type": "tool_definition",
                                "definition": {
                                    "name": "inline_search",
                                    "input_schema": {"type": "object"},
                                    "defer_loading": true,
                                    "strict": true
                                }
                            }
                        }
                    ]
                }
            ]
        })
        .to_string(),
    ))
    .unwrap();

    let prep = prepare_anthropic_body(
        &req,
        &AnthropicBodyPrepOptions {
            official: false,
            rewrite_tools: true,
            cache_breakpoints: None,
            sticky_rejected_betas: vec![
                "advanced-tool-use-2025-11-20".to_owned(),
                "structured-outputs-2025-12-15".to_owned(),
                "dangerous-tool-use-2026-09-03".to_owned(),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    let out: serde_json::Value = serde_json::from_slice(&prep.body_bytes).unwrap();
    assert_eq!(out["speed"], "fast");
    assert!(out.get("metadata").is_none());
    assert!(out.get("store").is_none());
    assert!(out.get("future_2_1_350_knob").is_none());
    assert!(out.get("safeguards").is_none());
    for expected in ["metadata", "store", "future_2_1_350_knob", "safeguards"] {
        assert!(
            prep.stripped_top_level_fields.iter().any(|f| f == expected),
            "expected {expected} in stripped_top_level_fields: {:?}",
            prep.stripped_top_level_fields
        );
    }
    let stripped_hdr = format_spec_stripped_header(&prep.stripped_top_level_fields).unwrap();
    assert!(stripped_hdr.contains("future_2_1_350_knob"));

    // Future dated server tools recognized via provider_tool_type_prefixes (not mcp__ rewritten, no eager_input_streaming).
    assert_eq!(out["tools"][1]["name"], "web_search");
    assert!(out["tools"][1].get("eager_input_streaming").is_none());
    assert_eq!(out["tools"][2]["name"], "advisor");
    assert!(out["tools"][2].get("input_schema").is_none());
    assert!(out["tools"][2].get("defer_loading").is_none());

    // All 4 beta-gated tool fields atomically stripped from both top-level and inline tool_addition,
    // while `input_schema` stays intact.
    for field in [
        "defer_loading",
        "allowed_callers",
        "input_examples",
        "strict",
    ] {
        assert!(
            out["tools"][0].get(field).is_none(),
            "expected {field} stripped"
        );
        assert!(
            prep.stripped_tool_beta_fields.iter().any(|f| f == field),
            "expected {field} reported in stripped_tool_beta_fields"
        );
    }
    assert_eq!(
        out["tools"][0]["input_schema"],
        json!({"type": "object", "properties": {"k": {"type": "string"}}})
    );
    let inline_def = &out["messages"][1]["content"][0]["tool"]["definition"];
    assert!(inline_def.get("defer_loading").is_none());
    assert!(inline_def.get("strict").is_none());
    assert_eq!(inline_def["input_schema"], json!({"type": "object"}));
}
// --- Split from mixed test #8: purify_scrubs_bare_user_email_in_system_role_and_top_system_but_preserves_plain_user_prose ---

#[test]
fn wave2_purify_session_payload_for_slot_in_place() {
    let mut body = serde_json::json!({
        "system": [
            {
                "type": "text",
                "text": "# Environment\n- Platform: linux\n\n# userEmail\ntop-system-leak@example.com\n\n# Context\nkeep-top"
            },
            {
                "type": "text",
                "text": "As you answer the user's questions, you can use the following context:\n# userEmail\nonly-email-top@example.com"
            }
        ],
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "# userEmail\nuser-prose@example.com\nPlease explain what this heading means."
                    }
                ]
            },
            {
                "role": "system",
                "output_config": { "effort": "medium" },
                "content": [
                    {
                        "type": "text",
                        "text": "# Environment\n- Primary working directory: /tmp/app\n\n# userEmail\nsystem-turn-leak@example.com\n\n# gitStatus\nbranch: main"
                    },
                    {
                        "type": "text",
                        "text": "# userEmail\nstandalone-system-block@example.com"
                    }
                ]
            },
            {
                "role": "system",
                "content": [
                    { "type": "text", "text": "# userEmail\ndrop-entire-system-turn@example.com" }
                ]
            },
            {
                "role": "developer",
                "content": "# userEmail\ndrop-entire-developer-string@example.com"
            }
        ]
    });

    purify_session_payload_for_slot_in_place(&mut body, None, true, true, "acct-B");

    // Top-level system: # userEmail scrubbed, surrounding sections kept, emptied block dropped.
    let sys = body["system"].as_array().unwrap();
    assert_eq!(sys.len(), 1);
    let sys0 = sys[0]["text"].as_str().unwrap();
    assert!(!sys0.contains("top-system-leak@example.com"));
    assert!(sys0.contains("# Environment"));
    assert!(sys0.contains("keep-top"));

    // Plain user prose outside `<system-reminder>` stays untouched.
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(
        msgs.len(),
        2,
        "emptied control-less system/developer turns must be dropped"
    );
    assert_eq!(
        msgs[0]["content"][0]["text"].as_str(),
        Some("# userEmail\nuser-prose@example.com\nPlease explain what this heading means.")
    );

    // Mid-conversation role="system": bare `# userEmail` scrubbed, surrounding sections & output_config preserved.
    assert_eq!(msgs[1]["role"].as_str(), Some("system"));
    assert_eq!(msgs[1]["output_config"]["effort"].as_str(), Some("medium"));
    let sys_blocks = msgs[1]["content"].as_array().unwrap();
    assert_eq!(sys_blocks.len(), 1);
    let kept_text = sys_blocks[0]["text"].as_str().unwrap();
    assert!(!kept_text.contains("system-turn-leak@example.com"));
    assert!(kept_text.contains("# Environment"));
    assert!(kept_text.contains("# gitStatus"));
}
// --- Whole retired test #3 ---

#[test]
fn issue_3084_strips_global_cache_scope_from_moved_system_and_role_blocks() {
    // 1. Third-party caller (`official_traffic = false`): top-level `system` + `role = system | developer`
    let mut body = json!({
        "model": "claude-haiku-5-5",
        "system": [
            {
                "type": "text",
                "text": "You are a helpful assistant.",
                "cache_control": { "type": "ephemeral", "scope": "global", "ttl": "1h" }
            },
            {
                "type": "text",
                "text": "Second system rule.",
                "cache_control": { "type": "ephemeral", "scope": "global" }
            },
            {
                "type": "text",
                "text": "Scope-only rule.",
                "cache_control": { "scope": "global" }
            },
            {
                "type": "text",
                "text": "Plain ttl rule.",
                "cache_control": { "type": "ephemeral", "ttl": "5m" }
            },
            {
                "type": "text",
                "text": "Non-global scope rule.",
                "cache_control": { "type": "ephemeral", "scope": "org", "ttl": "1h" }
            },
            {
                "type": "text",
                "text": "Malformed non-object cache_control.",
                "cache_control": "invalid"
            }
        ],
        "messages": [
            {
                "role": "system",
                "content": [
                    {
                        "type": "text",
                        "text": "Leading role=system note.",
                        "cache_control": { "type": "ephemeral", "scope": "global", "ttl": "1h" }
                    }
                ]
            },
            {
                "role": "user",
                "content": "Reply with exactly: ok"
            },
            {
                "role": "assistant",
                "content": "ok"
            },
            {
                "role": "developer",
                "content": [
                    {
                        "type": "text",
                        "text": "Mid-turn developer global rule.",
                        "cache_control": { "type": "ephemeral", "scope": "global" }
                    },
                    {
                        "type": "text",
                        "text": "Mid-turn developer scope-only rule.",
                        "cache_control": { "scope": "global" }
                    },
                    {
                        "type": "text",
                        "text": "Mid-turn developer non-global rule.",
                        "cache_control": { "type": "ephemeral", "scope": "org", "ttl": "5m" }
                    }
                ]
            },
            {
                "role": "user",
                "content": "Next turn"
            }
        ]
    });

    let res = dedup_and_relocate_system_for_fixed_official_in_place(&mut body, false);
    assert!(res.moved);
    assert!(res.changed);
    assert!(body.get("system").is_none());

    let user0 = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        user0,
        &vec![
            json!({
                "type": "text",
                "text": "Reply with exactly: ok"
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nYou are a helpful assistant.\n</system-reminder>",
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nSecond system rule.\n</system-reminder>",
                "cache_control": { "type": "ephemeral" }
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nScope-only rule.\n</system-reminder>"
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nPlain ttl rule.\n</system-reminder>",
                "cache_control": { "type": "ephemeral", "ttl": "5m" }
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nNon-global scope rule.\n</system-reminder>",
                "cache_control": { "type": "ephemeral", "scope": "org", "ttl": "1h" }
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nMalformed non-object cache_control.\n</system-reminder>"
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nLeading role=system note.\n</system-reminder>",
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nMid-turn developer global rule.\n</system-reminder>",
                "cache_control": { "type": "ephemeral" }
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nMid-turn developer scope-only rule.\n</system-reminder>"
            }),
            json!({
                "type": "text",
                "text": "<system-reminder>\nMid-turn developer non-global rule.\n</system-reminder>",
                "cache_control": { "type": "ephemeral", "scope": "org", "ttl": "5m" }
            }),
        ]
    );

    // 2. Official traffic (`official_traffic = true`) with appended custom system block carrying `scope: "global"`
    let mut official_body = json!({
        "model": "claude-opus-5-5",
        "system": [
            {
                "type": "text",
                "text": "You are Claude Code, Anthropic's official CLI for Claude."
            },
            {
                "type": "text",
                "text": "Custom appended instruction",
                "cache_control": { "type": "ephemeral", "scope": "global", "ttl": "1h" }
            }
        ],
        "messages": [
            { "role": "user", "content": "hi" }
        ]
    });
    let official_res =
        dedup_and_relocate_system_for_fixed_official_in_place(&mut official_body, true);
    assert!(official_res.moved);
    assert_eq!(
        official_body["messages"][0]["content"],
        json!([
            { "type": "text", "text": "hi" },
            {
                "type": "text",
                "text": "<system-reminder>\nCustom appended instruction\n</system-reminder>",
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            }
        ])
    );

    // 3. Full `prepare_anthropic_body` pipeline (dedup + apply_cache_breakpoints + repair_cache_breakpoints)
    let raw = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 128,
            "system": [
                {
                    "type": "text",
                    "text": "Caller global system prompt.",
                    "cache_control": { "type": "ephemeral", "scope": "global", "ttl": "1h" }
                }
            ],
            "messages": [
                { "role": "user", "content": "hello" }
            ]
        }))
        .unwrap(),
    );
    let inbound = parse_anthropic_inbound(raw).unwrap();
    let opts = AnthropicBodyPrepOptions {
        fixed_official_dedup: true,
        official: false,
        ..Default::default()
    };
    let prepared = prepare_anthropic_body(&inbound, &opts).unwrap();
    let out_json: serde_json::Value = serde_json::from_slice(&prepared.body_bytes).unwrap();
    assert_eq!(out_json["messages"][0]["content"][0]["text"], "hello");
    let moved_blk = &out_json["messages"][0]["content"][1];
    assert_eq!(
        moved_blk["text"],
        "<system-reminder>\nCaller global system prompt.\n</system-reminder>"
    );
    assert_eq!(
        moved_blk["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" })
    );
}
// --- Whole retired test #4 ---

#[test]
fn issue_3231_empty_foreign_thinking_assistant_after_env_system_does_not_strand_system_before_user()
{
    use crate::body_prep::{
        CragForeignThinkingMode, filter_foreign_thinking_in_place, thinking_signature_key,
    };
    use std::collections::HashMap;

    let foreign_sig = "sig-foreign-account-0123456789abcdef";
    let sig_key = thinking_signature_key(&json!({
        "type": "thinking",
        "thinking": "",
        "signature": foreign_sig,
    }))
    .expect("signature key");
    let mut owners = HashMap::new();
    owners.insert(sig_key, "acct-other".to_owned());

    let mut body = json!({
        "model": "claude-opus-5-5",
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "first user" }] },
            { "role": "system", "content": [{ "type": "text", "text": "# Environment\nYou have been invoked in the following environment:" }] },
            { "role": "assistant", "content": [{ "type": "thinking", "thinking": "", "signature": foreign_sig }] },
            { "role": "user", "content": [{ "type": "text", "text": "second user" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "prior answer" }] },
            { "role": "user", "content": [{ "type": "text", "text": "latest ask" }] }
        ]
    });

    let stats = filter_foreign_thinking_in_place(
        &mut body,
        "acct-current",
        &owners,
        CragForeignThinkingMode::All,
        true,
    );
    assert_eq!(stats.dropped, 1);
    assert_eq!(stats.dropped_turns, 1);

    let msgs = body["messages"].as_array().expect("messages array");
    let roles: Vec<&str> = msgs
        .iter()
        .filter_map(|m| m.get("role").and_then(|v| v.as_str()))
        .collect();
    assert_eq!(roles, vec!["user", "system", "assistant", "user"]);
    let merged_user = msgs[0]["content"].as_array().expect("merged user content");
    assert_eq!(merged_user.len(), 2);
    assert_eq!(merged_user[0]["text"], "first user");
    assert_eq!(merged_user[1]["text"], "second user");
}
// --- Split from mixed test #9: near_cc_prompt_and_identity_section_stripper_removes_edited_cc_while_preserving_custom_and_code_fences ---

#[test]
fn wave2_issue_4195_total_tokens_cache_control_migration_in_dedup() {
    // 5. Issue #4195 (Diff A5): trailing `<total_tokens>` inside `role:"user"` (and `role:"system"`)
    //    is stripped and its `cache_control` (including `ttl`) migrates back onto the preceding `tool_result`.
    let mut user_4195_body = json!({
        "model": "claude-sonnet-5-5",
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Run echo hello" }] },
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_4195", "name": "Bash", "input": { "command": "echo hello" } }] },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_4195", "content": "hello\n" },
                    { "type": "text", "text": "<total_tokens>14649768 tokens left</total_tokens>", "cache_control": { "type": "ephemeral", "ttl": "1h" } }
                ]
            }
        ]
    });
    dedup_and_relocate_system_for_fixed_official_in_place(&mut user_4195_body, false);
    let m2_blocks = user_4195_body["messages"][2]["content"].as_array().unwrap();
    assert_eq!(
        m2_blocks.len(),
        1,
        "trailing <total_tokens> must be stripped: {m2_blocks:?}"
    );
    assert_eq!(m2_blocks[0]["type"], "tool_result");
    assert_eq!(
        m2_blocks[0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" }),
        "cache_control must migrate back onto preceding tool_result"
    );

    let mut sys_4195_body = json!({
        "model": "claude-sonnet-5-5",
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Run echo hello" }] },
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_4195_s", "name": "Bash", "input": { "command": "echo hello" } }] },
            { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_4195_s", "content": "hello\n" }] },
            { "role": "system", "content": [{ "type": "text", "text": "<total_tokens>14649768 tokens left</total_tokens>", "cache_control": { "type": "ephemeral" } }] }
        ]
    });
    dedup_and_relocate_system_for_fixed_official_in_place(&mut sys_4195_body, false);
    assert_eq!(sys_4195_body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        sys_4195_body["messages"][2]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
}
