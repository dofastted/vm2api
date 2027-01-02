use super::*;

fn gpt_policy_doc() -> Value {
    json!({
        "source": "codex",
        "models": {
            "gpt-5.4": {
                "id": "gpt-5.4",
                "enabled": true,
                "expose_fast": true,
                "params": { "max_tokens_default": 16384, "max_tokens_cap": 128000 },
                "catalog": { "service_tiers": [{ "id": "priority" }] }
            },
            "gpt-5.4-mini": {
                "id": "gpt-5.4-mini",
                "enabled": true,
                "expose_fast": false,
                "params": { "max_tokens_default": 16384, "max_tokens_cap": 128000 }
            },
            "gpt-5.3-codex": {
                "id": "gpt-5.3-codex",
                "enabled": false
            }
        }
    })
}

fn codex_vm(with_cred: bool) -> Value {
    json!({
        "id": "vm-cx1",
        "name": "codex-01",
        "status": "running",
        "schedulable": true,
        "codex_kernel": true,
        "device_id": "dev-cx-1",
        "claude": { "refresh_error": "credential_required" },
        "codex": { "has_access": with_cred, "has_refresh": false },
        "proxy": { "id": "px1", "host": "127.0.0.1", "port": 1080 }
    })
}

#[tokio::test]
async fn codex_test_chat_rejects_missing_credential_without_claude_error() {
    let vm = codex_vm(false);
    let policy = ModelPolicy::new(json!({ "models": {} }));
    let gpt = gpt_policy_doc();
    let routing = json!({});
    let transport = FakeTransport {
        seen: Mutex::new(Vec::new()),
        reply: Ok(ChatReply {
            status: 200,
            headers: Map::new(),
            content_type: "application/json".into(),
            body: b"{}".to_vec(),
        }),
    };
    let now = || 1_700_000_000_000_i64;
    let out = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "",
            prompt: "ping",
            max_tokens: None,
            reasoning_effort: None,
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: Some(false),
            codex_catalog_version: None,
            require_codex_terminal: false,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &transport,
    )
    .await;
    assert_eq!(out["ok"], false);
    assert_eq!(out["error"]["code"], "no_credential");
    assert_eq!(out["error"]["message"], "VM has no Codex credential");
    assert!(transport.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn codex_test_chat_sends_responses_payload_and_parses_sse() {
    let vm = codex_vm(true);
    let policy = ModelPolicy::new(json!({ "models": {} }));
    let gpt = gpt_policy_doc();
    let routing = json!({});
    let sse = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Codex!\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n",
    );
    let transport = FakeTransport {
        seen: Mutex::new(Vec::new()),
        reply: Ok(ChatReply {
            status: 200,
            headers: Map::new(),
            content_type: "text/event-stream".into(),
            body: sse.as_bytes().to_vec(),
        }),
    };
    let now = || 1_700_000_000_000_i64;
    let out = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "",
            prompt: "hello",
            max_tokens: None,
            reasoning_effort: None,
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: Some(true),
            codex_catalog_version: Some(Ok("0.181.2")),
            require_codex_terminal: true,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &transport,
    )
    .await;
    assert_eq!(out["ok"], true, "unexpected failure: {out}");
    assert_eq!(out["model"], "gpt-5.4");
    assert_eq!(out["text"], "Hello Codex!");
    assert_eq!(out["status"], 200);
    assert_eq!(out["stop_reason"], "completed");
    assert_eq!(out["credential_mode"], "codex");
    assert_eq!(out["inference_engine"], Value::Null);
    assert_eq!(out["dataplane"], Value::Null);
    assert_eq!(out["official_cc_inference"], Value::Null);
    assert_eq!(out["debug"]["path"], "/v1/responses");
    assert_eq!(out["debug"]["inbound_class"], "openai_responses");
    assert_eq!(
        out["debug"]["inbound_ua"],
        "codex_cli_rs/0.181.2 (linux x86_64)"
    );

    let sent = transport.seen.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let req = &sent[0];
    assert_eq!(req.path, "/v1/responses");
    assert_eq!(req.body["model"], "gpt-5.4");
    assert_eq!(req.body["stream"], true);
    assert_eq!(req.body["store"], false);
    assert_eq!(req.body["reasoning"]["effort"], "medium");
    assert_eq!(
        req.body["input"],
        json!([{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hello" }] }])
    );
    assert!(!req.headers.iter().any(|(k, _)| k == "anthropic-version"));
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "x-codex-installation-id" && v == "dev-cx-1")
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "session-id" && v == "kin-test-vm-cx1")
    );
}

#[tokio::test]
async fn codex_test_chat_handles_fast_alias_policy_rejection_and_incomplete_terminal() {
    let vm = codex_vm(true);
    let policy = ModelPolicy::new(json!({ "models": {} }));
    let gpt = gpt_policy_doc();
    let routing = json!({});
    let now = || 1_700_000_000_000_i64;

    let transport = FakeTransport {
        seen: Mutex::new(Vec::new()),
        reply: Ok(ChatReply {
            status: 200,
            headers: Map::new(),
            content_type: "application/json".into(),
            body: serde_json::to_vec(&json!({
                "id": "resp_json",
                "model": "gpt-5.4",
                "status": "completed",
                "output": [{ "content": [{ "type": "output_text", "text": "fast ok" }] }],
            }))
            .unwrap(),
        }),
    };
    let fast_out = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "gpt-5.4-fast",
            prompt: "hi",
            max_tokens: None,
            reasoning_effort: Some("high"),
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: Some(true),
            codex_catalog_version: None,
            require_codex_terminal: true,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &transport,
    )
    .await;
    assert_eq!(fast_out["ok"], true);
    assert_eq!(fast_out["model"], "gpt-5.4");
    assert_eq!(fast_out["text"], "fast ok");
    {
        let sent = transport.seen.lock().unwrap();
        assert_eq!(sent[0].body["service_tier"], "priority");
        assert_eq!(sent[0].body["reasoning"]["effort"], "high");
    }

    let disabled_out = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "gpt-5.3-codex",
            prompt: "hi",
            max_tokens: None,
            reasoning_effort: None,
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: Some(true),
            codex_catalog_version: None,
            require_codex_terminal: false,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &transport,
    )
    .await;
    assert_eq!(disabled_out["ok"], false);
    assert_eq!(disabled_out["error"]["code"], "model_not_allowed");

    let no_term = FakeTransport {
        seen: Mutex::new(Vec::new()),
        reply: Ok(ChatReply {
            status: 200,
            headers: Map::new(),
            content_type: "text/event-stream".into(),
            body: b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n"
                .to_vec(),
        }),
    };
    let inc_out = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "gpt-5.4",
            prompt: "hi",
            max_tokens: None,
            reasoning_effort: Some("none"),
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: Some(true),
            codex_catalog_version: None,
            require_codex_terminal: true,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &no_term,
    )
    .await;
    assert_eq!(inc_out["ok"], false);
    assert_eq!(inc_out["error"]["code"], "no_terminal_event");
    assert!(
        no_term.seen.lock().unwrap()[0]
            .body
            .get("reasoning")
            .is_none()
    );
}

#[tokio::test]
async fn codex_test_chat_default_model_unauthorized_and_unavailable_fast_alias() {
    let gpt = json!({
        "source": "codex",
        "models": {
            "gpt-5.4-mini": { "id": "gpt-5.4-mini", "enabled": true, "expose_fast": false },
            "gpt-5.4": { "id": "gpt-5.4", "enabled": true },
            "gpt-6.0": { "id": "gpt-6.0", "enabled": false }
        }
    });
    assert_eq!(default_gpt_test_model(&gpt).as_deref(), Some("gpt-5.4"));

    let vm = codex_vm(true);
    let policy = ModelPolicy::new(json!({ "models": {} }));
    let routing = json!({});
    let now = || 1_700_000_000_000_i64;
    let transport_401 = FakeTransport {
        seen: Mutex::new(Vec::new()),
        reply: Ok(ChatReply {
            status: 401,
            headers: Map::new(),
            content_type: "application/json".into(),
            body: serde_json::to_vec(&json!({ "error": { "message": "Unauthorized" } })).unwrap(),
        }),
    };

    let fast_unavail = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "gpt-5.4-mini-fast",
            prompt: "hi",
            max_tokens: None,
            reasoning_effort: None,
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: None,
            codex_catalog_version: None,
            require_codex_terminal: false,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &transport_401,
    )
    .await;
    assert_eq!(fast_unavail["ok"], false);
    assert_eq!(fast_unavail["error"]["code"], "model_fast_unavailable");

    let claude_model = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "claude-haiku-4-5-20251001",
            prompt: "hi",
            max_tokens: None,
            reasoning_effort: None,
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: None,
            codex_catalog_version: None,
            require_codex_terminal: false,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &transport_401,
    )
    .await;
    assert_eq!(claude_model["ok"], false);
    assert_eq!(claude_model["error"]["code"], "model_not_allowed");
    assert!(transport_401.seen.lock().unwrap().is_empty());

    let unauth = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "",
            prompt: "hi",
            max_tokens: None,
            reasoning_effort: None,
            timeout_ms: None,
            extra_headers: &[],
            now: &now,
            default_model: None,
            codex_has_credential: None,
            codex_catalog_version: None,
            require_codex_terminal: false,
            extra_input_content: None,
            skip_model_policy_check: false,
            max_text_chars: None,
        },
        &transport_401,
    )
    .await;
    assert_eq!(unauth["ok"], false);
    assert_eq!(unauth["error"]["code"], "oauth_unauthorized");
}

#[test]
fn question_probe_excludes_reasoning_commentary_and_unfinished_output() {
    let mut reply = ChatReply {
        status: 200,
        headers: Map::new(),
        content_type: "text/event-stream".into(),
        body: b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"21\"}\n\n".to_vec(),
    };
    assert!(!consume_responses(&reply, true, true).ok);
    reply.body.extend_from_slice(
        b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
    );
    assert_eq!(consume_responses(&reply, true, true).text, "21");
    reply.content_type = "application/json".into();
    reply.body = json!({"status":"completed", "output_text":"21", "output":[
        {"type":"reasoning", "content":[{"type":"output_text", "text":"21"}]},
        {"type":"message", "phase":"commentary", "content":[{"type":"output_text", "text":"21"}]}
    ]})
    .to_string()
    .into_bytes();
    assert!(consume_responses(&reply, true, true).text.is_empty());
}

#[tokio::test]
async fn question_probe_only_grades_completed_final_assistant_text() {
    let vm = codex_vm(true);
    let policy = ModelPolicy::new(json!({ "models": {} }));
    let gpt = gpt_policy_doc();
    let sid = "audio-probe-question-vm-cx1-uuid";
    let transport = FakeTransport {
        seen: Mutex::new(Vec::new()),
        reply: Ok(ChatReply {
            status: 200,
            headers: Map::new(),
            content_type: "text/event-stream".into(),
            body: concat!(
                "data: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"21\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"21\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
                "{\"type\":\"reasoning\",\"content\":[{\"type\":\"output_text\",\"text\":\"21\"}]},",
                "{\"type\":\"message\",\"role\":\"assistant\",\"phase\":\"final_answer\",\"content\":[{\"type\":\"output_text\",\"text\":\"22\"}]}]}}\n\n"
            ).as_bytes().to_vec(),
        }),
    };
    let out = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &json!({}),
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "test",
            model: "gpt-6.3-astra",
            prompt: "一道题",
            max_tokens: None,
            reasoning_effort: Some("low"),
            timeout_ms: Some(&json!(31000)),
            extra_headers: &[("x-session-id", sid), ("session-id", sid)],
            now: &|| 1_700_000_000_000,
            default_model: None,
            codex_has_credential: Some(true),
            codex_catalog_version: None,
            require_codex_terminal: true,
            extra_input_content: None,
            skip_model_policy_check: true,
            max_text_chars: None,
        },
        &transport,
    )
    .await;
    assert_eq!(out["ok"], true);
    assert_eq!(out["text"], "22");
    let seen = transport.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let req = &seen[0];
    assert_eq!(
        req.body["input"][0]["content"],
        json!([{"type":"input_text","text":"一道题"}])
    );
    assert_eq!(req.body["model"], "gpt-6.3-astra");
    assert_eq!(req.timeout_ms, 31000);
    for (k, v) in [
        ("x-kin-vm", "vm-cx1"),
        ("x-session-id", sid),
        ("session-id", sid),
    ] {
        assert!(
            req.headers
                .iter()
                .any(|(key, value)| key == k && value == v)
        );
    }
}

#[tokio::test]
async fn codex_test_chat_audio_probe_skips_policy_appends_content_and_overrides_session_headers() {
    let vm = codex_vm(true);
    let policy = ModelPolicy::new(json!({ "models": {} }));
    let gpt = gpt_policy_doc(); // does not include gpt-6.3-astra
    let routing = json!({});
    let now = || 1_700_000_000_000_i64;
    let transport = FakeTransport {
        seen: Mutex::new(Vec::new()),
        reply: Ok(ChatReply {
            status: 200,
            headers: Map::new(),
            content_type: "text/event-stream".into(),
            body: concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_audio\",\"model\":\"gpt-6.3-astra\",\"status\":\"completed\"}}\n\n"
            )
            .as_bytes()
            .to_vec(),
        }),
    };

    let sid = "audio-probe-vm-cx1-test-uuid";
    let audio_blocks =
        vec![json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="})];
    let headers = [("x-session-id", sid), ("session-id", sid)];
    let timeout_val = json!(45_000);

    let out = run_vm_test_chat(
        ChatInputs {
            vm: Some(&vm),
            vm_id: "vm-cx1",
            routing: &routing,
            policy: &policy,
            gpt_policy: Some(&gpt),
            api_key: "sk-master",
            model: "gpt-6.3-astra",
            prompt: "Reply OK",
            max_tokens: None,
            reasoning_effort: Some("low"),
            timeout_ms: Some(&timeout_val),
            extra_headers: &headers,
            now: &now,
            default_model: None,
            codex_has_credential: Some(true),
            codex_catalog_version: None,
            require_codex_terminal: true,
            extra_input_content: Some(&audio_blocks),
            skip_model_policy_check: true,
            max_text_chars: None,
        },
        &transport,
    )
    .await;

    assert_eq!(out["ok"], true);
    assert_eq!(out["status"], 200);
    assert_eq!(out["model"], "gpt-6.3-astra");
    assert_eq!(out["text"], "OK");

    let sent = transport.seen.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let req = &sent[0];
    assert_eq!(req.path, "/v1/responses");
    assert_eq!(req.body["model"], "gpt-6.3-astra");
    assert_eq!(req.body["stream"], true);
    assert_eq!(req.body["reasoning"]["effort"], "low");

    let content = req.body["input"][0]["content"]
        .as_array()
        .expect("user message content array");
    assert_eq!(content.len(), 2);
    assert_eq!(
        content[0],
        json!({ "type": "input_text", "text": "Reply OK" })
    );
    assert_eq!(content[1]["type"], "input_audio");
    assert!(
        content[1]["audio_url"]
            .as_str()
            .unwrap_or("")
            .starts_with("data:audio/wav;base64,")
    );

    let x_sids: Vec<&str> = req
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-session-id"))
        .map(|(_, v)| v.as_str())
        .collect();
    let sids: Vec<&str> = req
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("session-id"))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(x_sids, vec![sid]);
    assert_eq!(sids, vec![sid]);
}
