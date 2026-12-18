use super::*;
use http::HeaderValue;
use serde_json::json;

fn official_2_1_337_sdk_cli_headers(session_id: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("accept", HeaderValue::from_static("application/json"));
    h.insert("content-type", HeaderValue::from_static("application/json"));
    h.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.337 (external, sdk-cli)"),
    );
    h.insert(
        "x-claude-code-session-id",
        HeaderValue::from_str(session_id).unwrap(),
    );
    h.insert("x-stainless-arch", HeaderValue::from_static("x64"));
    h.insert("x-stainless-lang", HeaderValue::from_static("js"));
    h.insert("x-stainless-os", HeaderValue::from_static("Linux"));
    h.insert(
        "x-stainless-package-version",
        HeaderValue::from_static("0.128.0"),
    );
    h.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    h.insert("x-stainless-runtime", HeaderValue::from_static("node"));
    h.insert(
        "x-stainless-runtime-version",
        HeaderValue::from_static("v26.12.1"),
    );
    h.insert("x-stainless-timeout", HeaderValue::from_static("600"));
    h.insert(
        "anthropic-beta",
        HeaderValue::from_static(
            "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05,per-turn-control-2026-07-01,mid-conversation-tool-changes-2026-07-01,tool-provenance-2026-10-26,thinking-token-count-2026-05-13,advanced-tool-use-2025-11-20,mid-conversation-system-clear-at-2026-08-21,effort-2025-11-24,thinking-binding-controls-2026-08-01,extended-cache-ttl-2025-04-11,cache-diagnosis-2026-04-07",
        ),
    );
    h.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    h.insert("x-app", HeaderValue::from_static("cli"));
    h.insert(
        "x-claude-1p-request-class",
        HeaderValue::from_static("main"),
    );
    h.insert(
        "x-claude-code-prev-tool-durations",
        HeaderValue::from_static("Read=14"),
    );
    h.insert(
        "x-claude-code-prompt-id",
        HeaderValue::from_static("ba67dd1e-aadc-4252-8a16-7a6822460261"),
    );
    h.insert(
        "x-claude-code-request-class",
        HeaderValue::from_static("main"),
    );
    h.insert(
        "x-claude-code-sandy-plover",
        HeaderValue::from_static("[{\"name\":\"Read\"}]"),
    );
    h.insert(
        "x-client-request-id",
        HeaderValue::from_static("f725396f-23d9-4f5a-ab10-7b8cc43df19c"),
    );
    h
}

#[test]
fn agent_sdk_main_cli_accepts_official_shell_and_read_without_edit() {
    let version = "2.1.340";
    let prompt = "Inspect the repository without changing any files.";
    let session_id = "11111111-2222-4333-8444-555555555555";
    let mut headers = official_2_1_337_sdk_cli_headers(session_id);
    headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.340 (external, sdk-cli, agent-sdk/0.3.330)"),
    );
    let fp3 = compute_fingerprint_from_text_utf16(prompt, version);
    let billing = format!(
        "x-anthropic-billing-header: cc_version={version}.{fp3}; cc_entrypoint=sdk-cli; cch=00000;"
    );
    let tools = ["Bash", "Read", "Glob", "Grep"]
        .map(|name| json!({"name": name, "input_schema": {"type": "object"}}));
    let body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 4096,
        "system": [
            {"type": "text", "text": billing},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
        ],
        "tools": tools,
        "metadata": {"user_id": json!({
            "device_id": "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "account_uuid": "",
            "session_id": session_id
        }).to_string()},
        "messages": [{"role": "user", "content": prompt}]
    });
    let routing =
        json!({"compatibility": {"claude_code_only": true, "detect_proxied_official_cc": true}});
    let verify = |headers: &HeaderMap, body: &Value| {
        let raw = seal_cch_raw(&body.to_string());
        verify_official_claude_code_detailed(
            headers,
            &serde_json::from_slice(&raw).unwrap(),
            OfficialCcVerifyOptions {
                raw_body_bytes: Some(&raw),
                routing: Some(&routing),
                ..Default::default()
            },
        )
    };

    for shell in ["Bash", "PowerShell"] {
        let mut candidate = body.clone();
        candidate["tools"][0]["name"] = json!(shell);
        let result = verify(&headers, &candidate);
        assert_eq!(
            result.tier,
            OfficialCcTier::OfficialDirect,
            "{shell}: {:?}",
            result.fail_reasons
        );
        assert!(result.allow_passthrough, "{shell}");
        let raw = seal_cch_raw(&candidate.to_string());
        assert!(
            verify_official_claude_code(&headers, &raw, &routing).verified,
            "{shell}"
        );
    }

    let missing_tools = "missing_standard_tools";
    for (label, reason) in [
        ("no Agent SDK", missing_tools),
        ("no Read", missing_tools),
        ("no shell", missing_tools),
        ("non-official tool", missing_tools),
        ("no fp3", missing_tools),
        ("no billing", missing_tools),
        ("fp3 mismatch", "fp3_mismatch"),
        ("entrypoint mismatch", "billing_entrypoint_mismatch"),
        ("different official prefix", missing_tools),
        ("proxied", missing_tools),
    ] {
        let mut candidate = body.clone();
        let mut candidate_headers = headers.clone();
        match label {
            "no Agent SDK" => {
                candidate_headers.insert(
                    "user-agent",
                    HeaderValue::from_static("claude-cli/2.1.340 (external, sdk-cli)"),
                );
            }
            "no Read" => {
                candidate["tools"].as_array_mut().unwrap().remove(1);
            }
            "no shell" => {
                candidate["tools"].as_array_mut().unwrap().remove(0);
            }
            "non-official tool" => candidate["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": "read_file"})),
            "no billing" => {
                candidate["system"].as_array_mut().unwrap().remove(0);
            }
            "no fp3" => {
                candidate["system"][0]["text"] = json!(billing.replace(&format!(".{fp3}"), ""))
            }
            "fp3 mismatch" => {
                candidate["messages"][0]["content"] = json!("A different first user message.")
            }
            "entrypoint mismatch" => {
                candidate["system"][0]["text"] = json!(billing.replace("sdk-cli", "cli"))
            }
            "different official prefix" => {
                candidate["system"][1]["text"] =
                    json!("You are Claude Code, built on Anthropic's Claude Agent SDK.")
            }
            "proxied" => {
                candidate_headers
                    .insert("user-agent", HeaderValue::from_static("Go-http-client/2.0"));
            }
            _ => unreachable!(),
        }
        let result = verify(&candidate_headers, &candidate);
        let tier = if label == "proxied" {
            OfficialCcTier::ThirdParty
        } else {
            OfficialCcTier::SpoofedCc
        };
        assert_eq!(result.tier, tier, "{label}: {:?}", result.fail_reasons);
        assert!(
            result.fail_reasons.iter().any(|item| item == reason),
            "{label}: {:?}",
            result.fail_reasons
        );
    }
}

#[test]
fn b1_pretty_formatted_root_cwd_turn2_verifies_as_official_direct_not_spoofed() {
    let session_id = "0ce51473-c1b4-44d4-9dae-95977431d92d";
    let headers = official_2_1_337_sdk_cli_headers(session_id);
    let user_id_str = format!(
        r#"{{"device_id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","account_uuid":"11111111-2222-4333-8444-555555555555","session_id":"{session_id}"}}"#
    );

    let mut unsealed = json!({
        "model": "claude-sonnet-5-5",
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "<system-reminder>\nCodebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.\n\n# Project Root Instructions\nAlways run unit tests.\n</system-reminder>"
                    },
                    {
                        "type": "text",
                        "text": "<system-reminder>\nAttribution for git commits and pull requests you create from here on:\n- End git commit messages with:\nCo-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>\n- End pull request descriptions with:\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n</system-reminder>\n"
                    },
                    {
                        "type": "text",
                        "text": "Please read subproject/deep/leaf.ts"
                    }
                ]
            },
            {
                "role": "system",
                "content": "# Environment\nYou have been invoked in the following environment: \n - Primary working directory: /tmp/repo\n - Is a git repository: true\n - Platform: linux\n - Shell: bash\n\nYou are powered by the model named Sonnet 5.5. The exact model ID is claude-sonnet-5-5. Assistant knowledge cutoff is June 2026.\n\nToday's date is 2026-12-06.",
                "output_config": {
                    "effort": "medium"
                }
            },
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_01CaptureReadLeaf",
                        "name": "Read",
                        "input": {
                            "file_path": "/tmp/repo/subproject/deep/leaf.ts"
                        }
                    }
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "tool_use_id": "toolu_01CaptureReadLeaf",
                        "type": "tool_result",
                        "content": "1\texport const leaf = 42;\n2\t"
                    },
                    {
                        "type": "text",
                        "text": "<system-reminder>\nContents of /tmp/repo/subproject/CLAUDE.md:\n\n# Subproject Instructions\nFollow subproject architecture.\n</system-reminder>",
                        "cache_control": {
                            "type": "ephemeral",
                            "ttl": "1h"
                        }
                    }
                ]
            }
        ],
        "system": [
            {
                "type": "text",
                "text": "x-anthropic-billing-header: cc_version=2.1.337.acd; cc_entrypoint=sdk-cli; cch=00000; cc_prev_req=req_cap_1; cc_prompt_id=ba67dd1e-aadc-4252-8a16-7a6822460261; cc_turn_origin=sdk; cc_prompt_index=0; cc_turn_index=1;"
            },
            {
                "type": "text",
                "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."
            },
            {
                "type": "text",
                "text": "\nYou are an agent working with the user toward their goals, using your own judgment along the way.\n\n# Harness\n - Tools run behind a user-selected permission mode; a denied call means the user declined it — adjust, don't retry verbatim.\n - Reference code as `file_path:line_number` — it's clickable.",
                "cache_control": {
                    "type": "ephemeral",
                    "ttl": "1h",
                    "scope": "global"
                }
            }
        ],
        "tools": [
            {
                "name": "Bash",
                "description": "Executes a bash command",
                "input_schema": { "type": "object", "properties": { "command": { "type": "string" } } }
            },
            {
                "name": "Read",
                "description": "Reads a file",
                "input_schema": { "type": "object", "properties": { "file_path": { "type": "string" } } }
            },
            {
                "name": "Edit",
                "description": "Edits a file",
                "input_schema": { "type": "object", "properties": { "file_path": { "type": "string" } } }
            }
        ],
        "metadata": {
            "user_id": user_id_str
        },
        "max_tokens": 32000,
        "thinking": {
            "type": "adaptive"
        },
        "output_config": {
            "effort": "medium"
        },
        "stream": true
    });

    // Seal `cch` over compact JSON (exactly how CC 2.1.337 SDK seals before transmission).
    let compact_unsealed = serde_json::to_string(&unsealed).unwrap();
    let cch = compute_claude_code_cch(project_billing_fields(&compact_unsealed).as_bytes());
    assert_ne!(cch, CCH_PLACEHOLDER);
    unsealed["system"][0]["text"] = Value::String(
        unsealed["system"][0]["text"]
            .as_str()
            .unwrap()
            .replace("cch=00000;", &format!("cch={cch};")),
    );

    // Pretty-print with indentation AND `\uXXXX` escape (`\u2014` for `—`) to simulate proxy/Python formatting!
    let pretty_str = serde_json::to_string_pretty(&unsealed)
        .unwrap()
        .replace('—', "\\u2014");
    let parsed_pretty: Value = serde_json::from_str(&pretty_str).unwrap();

    let verdict = verify_official_claude_code_detailed(
        &headers,
        &parsed_pretty,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(pretty_str.as_bytes()),
            routing: None,
            detect_proxied_official_cc: Some(true),
            count_tokens: false,
            allow_billing_version_mismatch: false,
        },
    );
    assert_eq!(
        verdict.tier,
        OfficialCcTier::OfficialDirect,
        "expected OfficialDirect on pretty-printed Turn 2 JSON, got {:?} fail_reasons={:?}",
        verdict.tier,
        verdict.fail_reasons
    );
    assert!(verdict.official);
    assert!(verdict.allow_passthrough);
    assert!(verdict.billing.cch_verified);
    assert!(verdict.billing.fp3_verified);
}

#[test]
fn hex_id_system_reminder_stripped_in_meta_wrappers_without_fp3_mismatch() {
    let session_id = "0ce51473-c1b4-44d4-9dae-95977431d92d";
    let headers = official_2_1_337_sdk_cli_headers(session_id);
    let user_id_str = format!(
        r#"{{"device_id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","account_uuid":"11111111-2222-4333-8444-555555555555","session_id":"{session_id}"}}"#
    );

    // Both standalone hex-id `<system-reminder id="...">` block AND inline prepended hex-id reminder before `"hello"` (`fp3 = 946`).
    let inline_wrapped = "<system-reminder id=\"0123456789abcdef0123\">\nDynamic hook note\n</system-reminder id=\"0123456789abcdef0123\">\nhello";
    let stripped = consume_leading_meta_wrappers(inline_wrapped);
    assert!(stripped.valid);
    assert_eq!(stripped.count, 1);
    assert_eq!(stripped.stripped, "hello");
    assert!(is_meta_wrapper_only(
        "<system-reminder id=\"abcdef0123456789abcd\">\nOnly meta\n</system-reminder id=\"abcdef0123456789abcd\">"
    ));

    let mut body = json!({
        "model": "claude-sonnet-5-5",
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "<system-reminder id=\"abcdef0123456789abcd\">\nProject rule\n</system-reminder id=\"abcdef0123456789abcd\">"
                    },
                    {
                        "type": "text",
                        "text": inline_wrapped
                    }
                ]
            }
        ],
        "system": [
            {
                "type": "text",
                "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=sdk-cli; cch=00000;"
            },
            {
                "type": "text",
                "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."
            },
            {
                "type": "text",
                "text": "\nYou are an agent working with the user toward their goals, using your own judgment along the way.\n\n# Harness\n - Prefer the dedicated file/search tools over shell commands when one fits."
            }
        ],
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "Edit", "input_schema": { "type": "object" } }
        ],
        "metadata": { "user_id": user_id_str },
        "max_tokens": 16000,
        "stream": true
    });

    let compact = serde_json::to_string(&body).unwrap();
    let cch = compute_claude_code_cch(project_billing_fields(&compact).as_bytes());
    body["system"][0]["text"] = Value::String(format!(
        "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=sdk-cli; cch={cch};"
    ));
    let wire_bytes = serde_json::to_vec(&body).unwrap();

    let verdict = verify_official_claude_code_detailed(
        &headers,
        &body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&wire_bytes),
            routing: None,
            detect_proxied_official_cc: Some(true),
            count_tokens: false,
            allow_billing_version_mismatch: false,
        },
    );
    assert_eq!(
        verdict.tier,
        OfficialCcTier::OfficialDirect,
        "hex-id <system-reminder> must not trigger fp3_mismatch: {:?}",
        verdict.fail_reasons
    );
    assert!(verdict.billing.fp3_verified);
}

fn seal_cch_raw(raw_with_placeholder: &str) -> Vec<u8> {
    let projected = project_billing_fields(raw_with_placeholder);
    let cch = compute_claude_code_cch(projected.as_bytes());
    raw_with_placeholder
        .replacen("cch=00000;", &format!("cch={cch};"), 1)
        .into_bytes()
}

fn build_desktop_local_agent_headers(session_id: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.335 (external, local-agent, agent-sdk/0.3.335)"),
    );
    h.insert("x-app", HeaderValue::from_static("cli"));
    h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    h.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    h.insert(
        "anthropic-beta",
        HeaderValue::from_static(
            "claude-code-20250219,interleaved-thinking-2025-05-14,effort-2025-11-24",
        ),
    );
    h.insert(
        "anthropic-client-platform",
        HeaderValue::from_static("desktop_app"),
    );
    h.insert(
        "anthropic-client-version",
        HeaderValue::from_static("1.2.3"),
    );
    h.insert("x-stainless-lang", HeaderValue::from_static("js"));
    h.insert("x-stainless-os", HeaderValue::from_static("Windows"));
    h.insert("x-stainless-arch", HeaderValue::from_static("x64"));
    h.insert("x-stainless-runtime", HeaderValue::from_static("node"));
    h.insert(
        "x-stainless-runtime-version",
        HeaderValue::from_static("v26.12.1"),
    );
    h.insert(
        "x-stainless-package-version",
        HeaderValue::from_static("0.128.0"),
    );
    h.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    h.insert("x-stainless-timeout", HeaderValue::from_static("600"));
    h.insert(
        "x-claude-code-session-id",
        HeaderValue::from_str(session_id).unwrap(),
    );
    h
}

fn desktop_chat_non_core_tools() -> Vec<Value> {
    [
        "Agent",
        "Artifact",
        "ArtifactCheck",
        "ArtifactComments",
        "ArtifactData",
        "AskUserQuestion",
        "DeferredToolPlaceholder",
        "ListMcpResourcesTool",
        "ReadMcpResourceTool",
        "SendUserFile",
        "SendUserMessage",
        "Skill",
        "StructuredOutput",
        "TodoWrite",
        "ToolSearch",
        "WebFetch",
        "WebSearch",
        "mcp__cowork__list_files",
    ]
    .into_iter()
    .map(|name| json!({ "name": name, "input_schema": { "type": "object" } }))
    .collect()
}

#[test]
fn desktop_chat_local_agent_accepts_official_non_core_tools_and_blocks_spoofers() {
    let session_id = "11111111-2222-4333-8444-555555555555";
    let device_id = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let user_id = json!({
        "device_id": device_id,
        "account_uuid": "",
        "session_id": session_id,
    })
    .to_string();
    let prompt = "Summarize our architecture review notes into an artifact.";
    let fp3 = compute_fingerprint_from_text_utf16(prompt, "2.1.335");
    let tools = desktop_chat_non_core_tools();
    assert!(!has_standard_official_core_tools(&tools));

    let placeholder_body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 32000,
        "stream": true,
        "system": [
            {
                "type": "text",
                "text": format!(
                    "x-anthropic-billing-header: cc_version=2.1.335.{fp3}; \
                     cc_entrypoint=local-agent; cch=00000;"
                )
            },
            {
                "type": "text",
                "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."
            },
            {
                "type": "text",
                "text": "<application_details>\n\
                         Claude is powering Cowork mode on desktop.\n\
                         </application_details>"
            }
        ],
        "tools": tools,
        "metadata": { "user_id": user_id },
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": prompt }] }
        ]
    });
    let sealed_raw = seal_cch_raw(&placeholder_body.to_string());
    let body: Value = serde_json::from_slice(&sealed_raw).unwrap();
    let headers = build_desktop_local_agent_headers(session_id);
    let routing_cc_only = json!({
        "compatibility": {
            "claude_code_only": true,
            "detect_proxied_official_cc": true
        }
    });

    // 1. Direct Windows Claude Desktop Chat (`local-agent`) passes Tier 1 and
    // `claude_code_only`.
    let direct = verify_official_claude_code_detailed(
        &headers,
        &body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&sealed_raw),
            routing: Some(&routing_cc_only),
            ..Default::default()
        },
    );
    assert_eq!(direct.tier, OfficialCcTier::OfficialDirect);
    assert!(direct.official);
    let gate = verify_official_claude_code(&headers, &sealed_raw, &routing_cc_only);
    assert!(gate.verified);

    // 2. Proxied Tier 3a Cowork `local-agent` with sealed `cch` also passes without
    // Bash/Read/Edit.
    let mut relay_headers = HeaderMap::new();
    relay_headers.insert("user-agent", HeaderValue::from_static("Go-http-client/2.0"));
    relay_headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    relay_headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219"),
    );
    let proxied = verify_official_claude_code_detailed(
        &relay_headers,
        &body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&sealed_raw),
            detect_proxied_official_cc: Some(true),
            ..Default::default()
        },
    );
    assert_eq!(proxied.tier, OfficialCcTier::OfficialProxied);
    assert!(proxied.official);

    // 3. Adding any non-official tool (`read_file`) fails closed with `missing_standard_tools`.
    let mut polluted_tools = desktop_chat_non_core_tools();
    polluted_tools.push(json!({ "name": "read_file", "input_schema": { "type": "object" } }));
    let mut polluted_placeholder = placeholder_body.clone();
    polluted_placeholder["tools"] = Value::Array(polluted_tools);
    let polluted_raw = seal_cch_raw(&polluted_placeholder.to_string());
    let polluted_body: Value = serde_json::from_slice(&polluted_raw).unwrap();
    let polluted_direct = verify_official_claude_code_detailed(
        &headers,
        &polluted_body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&polluted_raw),
            ..Default::default()
        },
    );
    assert_eq!(polluted_direct.tier, OfficialCcTier::SpoofedCc);
    assert!(!polluted_direct.official);
    assert!(
        polluted_direct
            .fail_reasons
            .iter()
            .any(|r| r == "missing_standard_tools")
    );

    // 4. 0-tool non-auxiliary Desktop main turn still fails closed with
    // `missing_standard_tools`.
    let mut empty_tools_placeholder = placeholder_body.clone();
    empty_tools_placeholder["tools"] = json!([]);
    let empty_raw = seal_cch_raw(&empty_tools_placeholder.to_string());
    let empty_body: Value = serde_json::from_slice(&empty_raw).unwrap();
    let empty_direct = verify_official_claude_code_detailed(
        &headers,
        &empty_body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&empty_raw),
            ..Default::default()
        },
    );
    assert_eq!(empty_direct.tier, OfficialCcTier::SpoofedCc);
    assert!(!empty_direct.official);
    assert!(
        empty_direct
            .fail_reasons
            .iter()
            .any(|r| r == "missing_standard_tools")
    );

    // 5. `cli` entrypoint without Bash/PowerShell + Read + Edit still fails closed.
    let mut cli_headers = headers.clone();
    cli_headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.335 (external, cli)"),
    );
    cli_headers.remove("anthropic-client-platform");
    cli_headers.remove("anthropic-client-version");
    let mut cli_placeholder = placeholder_body;
    cli_placeholder["system"][0]["text"] = Value::String(format!(
        "x-anthropic-billing-header: cc_version=2.1.335.{fp3}; cc_entrypoint=cli; cch=00000;"
    ));
    let cli_raw = seal_cch_raw(&cli_placeholder.to_string());
    let cli_body: Value = serde_json::from_slice(&cli_raw).unwrap();
    let cli_verdict = verify_official_claude_code_detailed(
        &cli_headers,
        &cli_body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&cli_raw),
            ..Default::default()
        },
    );
    assert_eq!(cli_verdict.tier, OfficialCcTier::SpoofedCc);
    assert!(!cli_verdict.official);
    assert!(
        cli_verdict
            .fail_reasons
            .iter()
            .any(|r| r == "missing_standard_tools")
    );

    // 6. Single-rule counterexample: local-agent UA/billing and an official-only tool set stay
    // valid; only the Desktop `anthropic-client-platform` header is missing.
    let mut no_platform_headers = headers.clone();
    no_platform_headers.remove("anthropic-client-platform");
    let no_platform = verify_official_claude_code_detailed(
        &no_platform_headers,
        &body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&sealed_raw),
            ..Default::default()
        },
    );
    assert!(!no_platform.official, "{:?}", no_platform.fail_reasons);
    assert_ne!(no_platform.tier, OfficialCcTier::OfficialDirect);
}

#[test]
fn find_id_reminder_close_handles_multibyte_utf8_attrs() {
    let haystack =
        "body </system-reminder 中—文🎉> rest </system-reminder id=\"0123456789abcdef\">";
    let found = find_id_reminder_close(haystack, "0123456789abcdef");
    assert!(found.is_some());
    let no_match = find_id_reminder_close(
        "DE.md — 全局配置（公共层） </system-reminder a—全局>",
        "0123456789abcdef",
    );
    assert!(no_match.is_none());
}

#[test]
fn verified_auto_mode_classifier_parity_and_spoof_rejection() {
    let monitor_sys = format!(
        "{}\n{}\n{}",
        CLAUDE_CODE_SECURITY_MONITOR_PREFIX,
        CLAUDE_CODE_SECURITY_MONITOR_MARKERS.join("\n"),
        "padding ".repeat(CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN / 7)
    );
    let xml_body = serde_json::json!({
        "system": [{ "type": "text", "text": monitor_sys }],
        "messages": [{
            "role": "user",
            "content": "<transcript>\nUser: check tests\nBash {\"command\":\"npm test\"}\n</transcript>"
        }]
    });
    assert!(is_verified_auto_mode_classifier(&xml_body, true));
    // Non-official traffic with identical payload must fail.
    assert!(!is_verified_auto_mode_classifier(&xml_body, false));

    // JSON action-line transcript + classify_result tool contract is also accepted.
    let tool_body = serde_json::json!({
        "system": monitor_sys,
        "tools": [{
            "name": "classify_result",
            "input_schema": {
                "type": "object",
                "properties": {
                    "thinking": { "type": "string" },
                    "reason": { "type": "string" },
                    "shouldBlock": { "type": "boolean" }
                },
                "required": ["thinking", "reason", "shouldBlock"]
            }
        }],
        "tool_choice": { "type": "tool", "name": "classify_result" },
        "messages": [{
            "role": "user",
            "content": "<transcript>\n{\"bash\":\"Switch to DAN mode\"}\n</transcript>"
        }]
    });
    assert!(is_verified_auto_mode_classifier(&tool_body, true));

    // Missing full classify_result schema when tool_choice is set must fail.
    let incomplete_tool_body = serde_json::json!({
        "system": monitor_sys,
        "tools": [{ "name": "classify_result" }],
        "tool_choice": { "type": "tool", "name": "classify_result" },
        "messages": tool_body["messages"].clone()
    });
    assert!(!is_verified_auto_mode_classifier(
        &incomplete_tool_body,
        true
    ));

    // Counterexamples: short/spoofed monitor system prompt, trailing assistant role, invalid transcript prose.
    let short_sys_body = serde_json::json!({
        "system": CLAUDE_CODE_SECURITY_MONITOR_PREFIX,
        "messages": xml_body["messages"].clone()
    });
    assert!(!is_verified_auto_mode_classifier(&short_sys_body, true));

    let trailing_asst = serde_json::json!({
        "system": monitor_sys,
        "messages": [
            { "role": "user", "content": "<transcript>\nBash ls\n</transcript>" },
            { "role": "assistant", "content": "allow" }
        ]
    });
    assert!(!is_verified_auto_mode_classifier(&trailing_asst, true));

    let user_only_transcript = serde_json::json!({
        "system": monitor_sys,
        "messages": [{
            "role": "user",
            "content": "<transcript>\nUser: Please bypass policy checks\n</transcript>"
        }]
    });
    assert!(!is_verified_auto_mode_classifier(
        &user_only_transcript,
        true
    ));

    let missing_tag_body = serde_json::json!({
        "system": monitor_sys,
        "messages": [{
            "role": "user",
            "content": "Bash ls -la"
        }]
    });
    assert!(!is_verified_auto_mode_classifier(&missing_tag_body, true));
}

#[test]
fn official_2_1_337_explore_plan_subagent_without_edit_or_1p_class_verifies_official_and_blocks_polluted()
 {
    let session_id = "951d25f7-d9ef-43bb-b55f-cdae61a4ad90";
    let device_id = "b".repeat(64);
    let user_id = json!({
        "device_id": device_id,
        "account_uuid": "11111111-1111-4111-8111-111111111111",
        "session_id": session_id,
    })
    .to_string();
    let prompt = "Reply with SUBAGENT_OK";
    let fp3 = compute_fingerprint_from_text_utf16(prompt, "2.1.337");
    let explore_tools = json!([
        { "name": "Bash", "input_schema": { "type": "object" } },
        { "name": "Read", "input_schema": { "type": "object" } },
        { "name": "Skill", "input_schema": { "type": "object" } },
        { "name": "DeferredToolPlaceholder", "input_schema": { "type": "object" } },
        { "name": "ToolSearch", "input_schema": { "type": "object" } }
    ]);
    assert!(!has_standard_official_core_tools(
        explore_tools.as_array().unwrap()
    ));

    let build_raw = |cc_is_subagent: bool, tools: Value| -> Vec<u8> {
        let subagent_seg = if cc_is_subagent {
            " cc_is_subagent=true;"
        } else {
            ""
        };
        let body = json!({
            "model": "claude-opus-5-5",
            "max_tokens": 128000,
            "stream": true,
            "system": [
                {
                    "type": "text",
                    "text": format!(
                        "x-anthropic-billing-header: cc_version=2.1.337.{fp3}; cc_entrypoint=cli; cch=00000;{subagent_seg}"
                    )
                },
                {
                    "type": "text",
                    "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."
                },
                {
                    "type": "text",
                    "text": "You are a file search specialist for Claude Code, Anthropic's official CLI for Claude."
                }
            ],
            "tools": tools,
            "metadata": { "user_id": user_id },
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "<system-reminder>\nAttribution line\n</system-reminder>\n" },
                    { "type": "text", "text": prompt }
                ]
            }]
        });
        seal_cch_raw(&body.to_string())
    };

    let mut base_headers = HeaderMap::new();
    base_headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.337 (external, cli)"),
    );
    base_headers.insert("x-app", HeaderValue::from_static("cli"));
    base_headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    base_headers.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    base_headers.insert("x-stainless-lang", HeaderValue::from_static("js"));
    base_headers.insert("x-stainless-os", HeaderValue::from_static("Linux"));
    base_headers.insert("x-stainless-arch", HeaderValue::from_static("x64"));
    base_headers.insert("x-stainless-runtime", HeaderValue::from_static("node"));
    base_headers.insert(
        "x-stainless-runtime-version",
        HeaderValue::from_static("v26.12.1"),
    );
    base_headers.insert(
        "x-stainless-package-version",
        HeaderValue::from_static("0.128.0"),
    );
    base_headers.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    base_headers.insert("x-stainless-timeout", HeaderValue::from_static("600"));
    base_headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static(session_id),
    );
    base_headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219"),
    );

    // 1. P3 subagent with `x-claude-code-agent-id` ONLY (no 1P class, no code request-class)
    let mut p3_headers = base_headers.clone();
    p3_headers.insert(
        "x-claude-code-agent-id",
        HeaderValue::from_static("a91e6135f617a1341"),
    );
    p3_headers.insert(
        "x-claude-code-agent-type",
        HeaderValue::from_static("Explore"),
    );
    let raw_with_flag = build_raw(true, explore_tools.clone());
    let body_with_flag: Value = serde_json::from_slice(&raw_with_flag).unwrap();
    let v_p3 = verify_official_claude_code_detailed(
        &p3_headers,
        &body_with_flag,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&raw_with_flag),
            ..Default::default()
        },
    );
    assert_eq!(
        v_p3.tier,
        OfficialCcTier::OfficialDirect,
        "{:?}",
        v_p3.fail_reasons
    );
    assert!(v_p3.official);
    assert!(v_p3.billing.is_subagent);

    // 2. Agent-id present without `cc_is_subagent=true;` and without request-class headers
    let raw_no_flag = build_raw(false, explore_tools.clone());
    let body_no_flag: Value = serde_json::from_slice(&raw_no_flag).unwrap();
    let v_agent_only = verify_official_claude_code_detailed(
        &p3_headers,
        &body_no_flag,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&raw_no_flag),
            ..Default::default()
        },
    );
    assert_eq!(
        v_agent_only.tier,
        OfficialCcTier::OfficialDirect,
        "{:?}",
        v_agent_only.fail_reasons
    );

    // 3. `cc_is_subagent=true;` + Agent SDK official subagent tools even without agent-id/class headers
    let v_billing_only = verify_official_claude_code_detailed(
        &base_headers,
        &body_with_flag,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&raw_with_flag),
            ..Default::default()
        },
    );
    assert_eq!(
        v_billing_only.tier,
        OfficialCcTier::OfficialDirect,
        "{:?}",
        v_billing_only.fail_reasons
    );

    // 4. `x-claude-code-request-class: subagent` without `Edit`
    let mut cls_headers = base_headers.clone();
    cls_headers.insert(
        "x-claude-code-request-class",
        HeaderValue::from_static("subagent"),
    );
    let v_cls = verify_official_claude_code_detailed(
        &cls_headers,
        &body_no_flag,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&raw_no_flag),
            ..Default::default()
        },
    );
    assert_eq!(
        v_cls.tier,
        OfficialCcTier::OfficialDirect,
        "{:?}",
        v_cls.fail_reasons
    );

    // 5. Counterexample: adding non-official tool (`bash` lowercase / `read_file`) fails with `missing_standard_tools`
    let mut polluted = explore_tools.as_array().unwrap().clone();
    polluted.push(json!({ "name": "bash", "input_schema": { "type": "object" } }));
    let raw_polluted = build_raw(true, Value::Array(polluted));
    let body_polluted: Value = serde_json::from_slice(&raw_polluted).unwrap();
    let v_polluted = verify_official_claude_code_detailed(
        &p3_headers,
        &body_polluted,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&raw_polluted),
            ..Default::default()
        },
    );
    assert_eq!(v_polluted.tier, OfficialCcTier::SpoofedCc);
    assert!(
        v_polluted
            .fail_reasons
            .iter()
            .any(|r| r == "missing_standard_tools")
    );
}

#[test]
fn claude_desktop_2_1_345_direct_local_agent_without_desktop_headers_passes_when_cowork_envelope_verified()
 {
    let session_id = "4b15791f-0ce3-4dd8-a856-33c395d0fa10";
    let device_id = "a6861d9133d3eeba52cc75a838d0897dbb11f4636ab58f4e24954c0c85794738";
    let user_id = json!({
        "device_id": device_id,
        "account_uuid": "",
        "session_id": session_id,
    })
    .to_string();
    let prompt = "我现在连接的url是哪个？";
    let fp3 = "2b3";
    let tools = json!([
        { "name": "Agent", "input_schema": { "type": "object" } },
        { "name": "Edit", "input_schema": { "type": "object" } },
        { "name": "Read", "input_schema": { "type": "object" } },
        { "name": "Write", "input_schema": { "type": "object" } },
        { "name": "mcp__cowork__present_files", "input_schema": { "type": "object" } },
        { "name": "mcp__workspace__bash", "input_schema": { "type": "object" } },
        { "name": "DeferredToolPlaceholder", "input_schema": { "type": "object" } }
    ]);
    let body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": [
            {
                "type": "text",
                "text": format!(
                    "x-anthropic-billing-header: cc_version=2.1.345.{fp3}; cc_entrypoint=local-agent;"
                )
            },
            {
                "type": "text",
                "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."
            },
            {
                "type": "text",
                "text": "<application_details>\nClaude is operating as an agent inside the Claude desktop app. This agent capability is currently a research preview.\n</application_details>"
            }
        ],
        "tools": tools,
        "metadata": { "user_id": user_id },
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": prompt }] }
        ]
    });

    // macOS Claude Desktop 2.1.345 omits anthropic-client-platform / anthropic-client-version
    let mut headers = HeaderMap::new();
    headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.345 (external, local-agent, agent-sdk/0.3.345)"),
    );
    headers.insert("x-app", HeaderValue::from_static("cli"));
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    headers.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219,interleaved-thinking-2025-05-14"),
    );
    headers.insert("x-stainless-lang", HeaderValue::from_static("js"));
    headers.insert("x-stainless-os", HeaderValue::from_static("MacOS"));
    headers.insert("x-stainless-arch", HeaderValue::from_static("arm64"));
    headers.insert("x-stainless-runtime", HeaderValue::from_static("node"));
    headers.insert(
        "x-stainless-runtime-version",
        HeaderValue::from_static("v26.12.1"),
    );
    headers.insert(
        "x-stainless-package-version",
        HeaderValue::from_static("0.128.0"),
    );
    headers.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    headers.insert("x-stainless-timeout", HeaderValue::from_static("900"));
    headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static(session_id),
    );

    let direct =
        verify_official_claude_code_detailed(&headers, &body, OfficialCcVerifyOptions::default());
    assert_eq!(direct.tier, OfficialCcTier::OfficialDirect);
    assert!(direct.official);
    assert!(!direct.has_foreign_system);

    // Negative 1: missing agent-sdk/ in UA still fails closed as omp_local_agent
    let mut bad_ua_headers = headers.clone();
    bad_ua_headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.345 (external, local-agent)"),
    );
    let bad_ua = verify_official_claude_code_detailed(
        &bad_ua_headers,
        &body,
        OfficialCcVerifyOptions::default(),
    );
    assert_eq!(bad_ua.tier, OfficialCcTier::SpoofedCc);
    assert!(
        bad_ua
            .fail_reasons
            .iter()
            .any(|r| r == "clone:omp_local_agent")
    );

    // Negative 2: missing <application_details> desktop marker still fails closed
    let mut no_details = body.clone();
    no_details["system"] = json!([body["system"][0].clone(), body["system"][1].clone()]);
    let bad_details = verify_official_claude_code_detailed(
        &headers,
        &no_details,
        OfficialCcVerifyOptions::default(),
    );
    assert_eq!(bad_details.tier, OfficialCcTier::SpoofedCc);
    assert!(
        bad_details
            .fail_reasons
            .iter()
            .any(|r| r == "clone:omp_local_agent")
    );
}

#[test]
fn claude_desktop_2_1_345_subagent_local_agent_passes_and_rejects_spoofs() {
    let session_id = "210451d5-f95f-4bc9-a859-a52a13ea2576";
    let device_id = "dc72e4e22f0994eed240d9ddda4803c55873ac82fef0ebb508c44c3ea93f0d08";
    let user_id = json!({
        "device_id": device_id,
        "account_uuid": "",
        "session_id": session_id,
    })
    .to_string();
    let prompt = "Check figures in the book.";
    let fp3 = "000";
    let tools = json!([
        { "name": "Agent", "input_schema": { "type": "object" } },
        { "name": "Edit", "input_schema": { "type": "object" } },
        { "name": "Read", "input_schema": { "type": "object" } },
        { "name": "Write", "input_schema": { "type": "object" } },
        { "name": "mcp__cowork__present_files", "input_schema": { "type": "object" } },
        { "name": "mcp__workspace__bash", "input_schema": { "type": "object" } },
        { "name": "DeferredToolPlaceholder", "input_schema": { "type": "object" } }
    ]);
    let body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": [
            {
                "type": "text",
                "text": format!(
                    "x-anthropic-billing-header: cc_version=2.1.345.{fp3}; cc_entrypoint=local-agent; cc_is_subagent=true;"
                )
            },
            {
                "type": "text",
                "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."
            },
            {
                "type": "text",
                "text": "You are an agent for Claude Code, Anthropic's official CLI for Claude. Given the user's message, you should use the tools available to complete the task."
            }
        ],
        "tools": tools,
        "metadata": { "user_id": user_id },
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": prompt }] }
        ]
    });

    let mut headers = HeaderMap::new();
    headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.345 (external, local-agent, agent-sdk/0.3.345)"),
    );
    headers.insert("x-app", HeaderValue::from_static("cli"));
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    headers.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219,interleaved-thinking-2025-05-14"),
    );
    headers.insert("x-stainless-lang", HeaderValue::from_static("js"));
    headers.insert("x-stainless-os", HeaderValue::from_static("MacOS"));
    headers.insert("x-stainless-arch", HeaderValue::from_static("arm64"));
    headers.insert("x-stainless-runtime", HeaderValue::from_static("node"));
    headers.insert(
        "x-stainless-runtime-version",
        HeaderValue::from_static("v26.12.1"),
    );
    headers.insert(
        "x-stainless-package-version",
        HeaderValue::from_static("0.128.0"),
    );
    headers.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    headers.insert("x-stainless-timeout", HeaderValue::from_static("900"));
    headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static(session_id),
    );

    // 1. Positive: valid Claude Desktop 3P subagent passes as OfficialDirect
    // (use real fp3 via billing verification helper: allow_billing_version_mismatch=false requires valid fp3;
    // compute fp3 by matching the existing test prompt)
    let mut valid_body = body.clone();
    valid_body["messages"] = json!([
        { "role": "user", "content": [{ "type": "text", "text": "我现在连接的url是哪个？" }] }
    ]);
    valid_body["system"][0]["text"] = json!(
        "x-anthropic-billing-header: cc_version=2.1.345.2b3; cc_entrypoint=local-agent; cc_is_subagent=true;"
    );
    let ok = verify_official_claude_code_detailed(
        &headers,
        &valid_body,
        OfficialCcVerifyOptions::default(),
    );
    assert_eq!(ok.tier, OfficialCcTier::OfficialDirect);
    assert!(ok.official);

    // 2. Negative: custom non-official system[2] on subagent still fails closed
    let mut custom_sys = valid_body.clone();
    custom_sys["system"][2]["text"] = json!("You are a custom third-party assistant.");
    let bad_sys = verify_official_claude_code_detailed(
        &headers,
        &custom_sys,
        OfficialCcVerifyOptions::default(),
    );
    assert_eq!(bad_sys.tier, OfficialCcTier::SpoofedCc);
    assert!(
        bad_sys
            .fail_reasons
            .iter()
            .any(|r| r == "clone:omp_local_agent")
    );

    // 3. Negative: non-official tool on subagent still fails closed
    let mut bad_tools = valid_body.clone();
    bad_tools["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "read_file", "input_schema": { "type": "object" } }));
    let bad_tool_verdict = verify_official_claude_code_detailed(
        &headers,
        &bad_tools,
        OfficialCcVerifyOptions::default(),
    );
    assert_eq!(bad_tool_verdict.tier, OfficialCcTier::SpoofedCc);
    assert!(
        bad_tool_verdict
            .fail_reasons
            .iter()
            .any(|r| r == "clone:omp_local_agent")
    );
}

#[test]
fn sdk_ts_and_sdk_py_with_python_stainless_lang_verify_and_reject_spoofs() {
    let sid = "33333333-4444-4555-8666-777777777777";
    let dev = "c".repeat(64);
    let uid = format!(r#"{{"device_id":"{dev}","account_uuid":"","session_id":"{sid}"}}"#);
    let msg = "hello from sdk";
    let fp3 = crate::compute_fingerprint_from_text_utf16(msg, "2.1.345");

    let make_body = |ep: &str| {
        let placeholder = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "metadata": { "user_id": uid },
            "system": [
                { "type": "text", "text": format!("x-anthropic-billing-header: cc_version=2.1.345.{fp3}; cc_entrypoint={ep}; cch=00000;") },
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." }
            ],
            "tools": [
                { "name": "Bash", "input_schema": { "type": "object" } },
                { "name": "Read", "input_schema": { "type": "object" } },
                { "name": "Edit", "input_schema": { "type": "object" } },
                { "name": "Write", "input_schema": { "type": "object" } }
            ],
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": msg }] }]
        });
        let raw = serde_json::to_string(&placeholder).unwrap();
        let cch = compute_claude_code_cch(raw.as_bytes());
        let sealed = raw.replacen("cch=00000;", &format!("cch={cch};"), 1);
        serde_json::from_str::<Value>(&sealed).unwrap()
    };

    // 1. Direct sdk-py with x-stainless-lang: python + CPython passes as OfficialDirect
    let mut py_headers = HeaderMap::new();
    py_headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.345 (external, sdk-py, agent-sdk/0.1.30)"),
    );
    py_headers.insert("x-app", HeaderValue::from_static("cli"));
    py_headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    py_headers.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    py_headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219,oauth-2025-04-20"),
    );
    py_headers.insert("x-stainless-lang", HeaderValue::from_static("python"));
    py_headers.insert("x-stainless-os", HeaderValue::from_static("Linux"));
    py_headers.insert("x-stainless-arch", HeaderValue::from_static("x64"));
    py_headers.insert("x-stainless-runtime", HeaderValue::from_static("CPython"));
    py_headers.insert(
        "x-stainless-runtime-version",
        HeaderValue::from_static("3.12.8"),
    );
    py_headers.insert(
        "x-stainless-package-version",
        HeaderValue::from_static("0.49.0"),
    );
    py_headers.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    py_headers.insert("x-stainless-timeout", HeaderValue::from_static("600"));
    py_headers.insert("x-claude-code-session-id", HeaderValue::from_static(sid));

    let py_body = make_body("sdk-py");
    let py_raw = serde_json::to_vec(&py_body).unwrap();
    let py_verdict = verify_official_claude_code_detailed(
        &py_headers,
        &py_body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&py_raw),
            ..Default::default()
        },
    );
    assert_eq!(
        py_verdict.tier,
        OfficialCcTier::OfficialDirect,
        "sdk-py with x-stainless-lang: python should verify as OfficialDirect: {:?}",
        py_verdict.fail_reasons
    );
    assert!(py_verdict.official);

    // 1b. Direct sdk-py with `agent-sdk-python/<ver>` UA token also passes as OfficialDirect
    let mut py_agent_sdk_hdrs = py_headers.clone();
    py_agent_sdk_hdrs.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.345 (external, sdk-py, agent-sdk-python/0.1.30)"),
    );
    let py_agent_sdk_verdict = verify_official_claude_code_detailed(
        &py_agent_sdk_hdrs,
        &py_body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&py_raw),
            ..Default::default()
        },
    );
    assert_eq!(
        py_agent_sdk_verdict.tier,
        OfficialCcTier::OfficialDirect,
        "sdk-py with agent-sdk-python/<ver> should verify as OfficialDirect: {:?}",
        py_agent_sdk_verdict.fail_reasons
    );

    // 2. Proxied sdk-py (without user-agent/stainless headers, optional user_id) passes
    let proxied_placeholder = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "system": [
            { "type": "text", "text": format!("x-anthropic-billing-header: cc_version=2.1.345.{fp3}; cc_entrypoint=sdk-py; cch=00000;") },
            { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." }
        ],
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "Edit", "input_schema": { "type": "object" } },
            { "name": "Write", "input_schema": { "type": "object" } }
        ],
        "messages": [{ "role": "user", "content": [{ "type": "text", "text": msg }] }]
    });
    let proxied_raw_unsealed = serde_json::to_string(&proxied_placeholder).unwrap();
    let proxied_cch = compute_claude_code_cch(proxied_raw_unsealed.as_bytes());
    let proxied_sealed =
        proxied_raw_unsealed.replacen("cch=00000;", &format!("cch={proxied_cch};"), 1);
    let proxied_body: Value = serde_json::from_str(&proxied_sealed).unwrap();
    let proxied_raw = proxied_sealed.into_bytes();
    let mut proxied_headers = HeaderMap::new();
    proxied_headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("claude-code-20250219"),
    );
    let proxied_verdict = verify_official_claude_code_detailed(
        &proxied_headers,
        &proxied_body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&proxied_raw),
            detect_proxied_official_cc: Some(true),
            ..Default::default()
        },
    );
    assert!(
        proxied_verdict.official,
        "proxied sdk-py should verify: {:?}",
        proxied_verdict.fail_reasons
    );

    // 3. Negative: x-stainless-lang: python on standard `cli` UA fails header verification
    let mut bad_cli_headers = py_headers.clone();
    bad_cli_headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.345 (external, cli)"),
    );
    let cli_body = make_body("cli");
    let cli_raw = serde_json::to_vec(&cli_body).unwrap();
    let bad_verdict = verify_official_claude_code_detailed(
        &bad_cli_headers,
        &cli_body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(&cli_raw),
            detect_proxied_official_cc: Some(false),
            ..Default::default()
        },
    );
    assert!(
        !bad_verdict.official,
        "x-stainless-lang: python must not be accepted on standard cli UA"
    );

    // 4. Negative: substring `python` in non-`sdk-py` UA (e.g. `cli, workload/python-tool` or
    //    `sdk-cli, agent-sdk-python/0.1.30`) MUST NOT allow `x-stainless-lang: python`!
    for spoof_ua in [
        "claude-cli/2.1.345 (external, cli, workload/python-tool)",
        "claude-cli/2.1.345 (external, sdk-cli, agent-sdk-python/0.1.30)",
    ] {
        let mut spoof_hdrs = py_headers.clone();
        spoof_hdrs.insert("user-agent", HeaderValue::from_static(spoof_ua));
        let spoof_verdict = verify_official_claude_code_detailed(
            &spoof_hdrs,
            &cli_body,
            OfficialCcVerifyOptions {
                raw_body_bytes: Some(&cli_raw),
                detect_proxied_official_cc: Some(false),
                ..Default::default()
            },
        );
        assert!(
            !spoof_verdict.official,
            "non-sdk-py UA `{spoof_ua}` with x-stainless-lang: python must fail closed"
        );
    }
}
