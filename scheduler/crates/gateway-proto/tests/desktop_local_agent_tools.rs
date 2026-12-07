use gateway_proto::{
    OfficialCcTier, OfficialCcVerifyOptions, compute_claude_code_cch,
    compute_fingerprint_from_text_utf16, has_standard_official_core_tools, project_billing_fields,
    verify_official_claude_code, verify_official_claude_code_detailed,
};
use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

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
                "text": format!("x-anthropic-billing-header: cc_version=2.1.335.{fp3}; cc_entrypoint=local-agent; cch=00000;")
            },
            {
                "type": "text",
                "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."
            },
            {
                "type": "text",
                "text": "<application_details>\nClaude is powering Cowork mode on desktop.\n</application_details>"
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

    // 1. Direct Windows Claude Desktop Chat (`local-agent`) passes Tier 1 and `claude_code_only`.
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

    // 2. Proxied Tier 3a Cowork `local-agent` with sealed `cch` also passes without Bash/Read/Edit.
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

    // 4. 0-tool non-auxiliary Desktop main turn still fails closed with `missing_standard_tools`.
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
}
