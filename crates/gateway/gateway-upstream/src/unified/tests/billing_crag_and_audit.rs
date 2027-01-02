use super::super::*;
use super::support::{
    CaptureLogSink, NoopAuthStore, QaAllowAllGate, QaTestAuthStore, QaTestFleetStore,
    QaTestLogSink, make_qa_endpoint, spawn_qa_mock_server,
};
use gateway_proto::convert::parse_inbound_normalized;
use gateway_proto::wire::anthropic::record_anthropic_signature_owner;

#[tokio::test]
async fn crag_redaction_preserves_five_turn_history() {
    if std::env::var_os("REDACTION_TEST_CHILD").is_none() {
        let run = |secret: &str| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["crag_redaction_preserves_five_turn_history", "--nocapture"])
                .env("REDACTION_TEST_CHILD", "1")
                .env("VM2API_DB_SECRET", secret)
                .output()
                .unwrap();
            eprint!("{}", String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success());
            let stdout = String::from_utf8(out.stdout).unwrap();
            stdout
                .split_once("history digest ")
                .unwrap()
                .1
                .lines()
                .next()
                .unwrap()
                .to_owned()
        };
        let secret = uuid::Uuid::new_v4().to_string();
        let first = run(&secret);
        assert_eq!(first, run(&secret));
        assert_ne!(first, run(&uuid::Uuid::new_v4().to_string()));
        return;
    }

    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    let mut results = Vec::new();
    for channel in [
        TargetChannel::CcNativeCrag,
        TargetChannel::CcNativeShm,
        TargetChannel::GeminiCrag,
    ] {
        let gemini = channel == TargetChannel::GeminiCrag;
        for on in [false, true] {
            let routing = gateway_store::RoutingSnapshot {
                raw: json!({"redaction":{"enabled":on}}),
                ..Default::default()
            };
            let runner = super::thinking_signature_repair::build_single_anthropic_runner(
                "https://example.invalid",
                None,
                routing.raw.clone(),
            );
            let (enabled, engine) = build_redactor_from_routing(&routing.raw);
            assert_eq!(enabled, on);
            let mut messages = Vec::new();
            let mut history = Vec::new();
            let mut matches = 0;
            let mut lengths = Vec::new();
            let message = |role: &str, text: &str| {
                if gemini {
                    json!({"role":role,"parts":[{"text":text}]})
                } else {
                    json!({"role":role,"content":text})
                }
            };
            for turn in 1..=5 {
                messages.push(message(
                    "user",
                    &format!("Turn {turn}\n```text\nuser{turn}@fixture.invalid\n```"),
                ));
                let (endpoint_kind, path, body) = if gemini {
                    let path = "/v1beta/models/gemini-2.5-pro:generateContent";
                    (
                        InboundEndpointKind::Gemini {
                            path_and_query: path.into(),
                        },
                        path,
                        json!({"contents":messages}),
                    )
                } else {
                    (
                        InboundEndpointKind::AnthropicMessages,
                        "/v1/messages",
                        json!({"model":"claude-sonnet-4-6","max_tokens":256,
                            "cache_control":{"type":"ephemeral","ttl":"1h"},"messages":messages}),
                    )
                };
                let mut headers = HeaderMap::new();
                headers.insert("x-session-id", HeaderValue::from_static("history-session"));
                let ctx = UnifiedRequestContext {
                    request_id: format!("request-{turn}").into(),
                    endpoint_kind,
                    path: path.into(),
                    method: "POST".into(),
                    headers,
                    raw_body: Bytes::from(body.to_string()),
                    api_key: ApiKeyAuthRecord {
                        id: "history-key".into(),
                        ..Default::default()
                    },
                    client_ip: None,
                    device_id: None,
                };
                let parsed = ParsedInbound::from_raw(
                    ctx.endpoint_kind.clone(),
                    ctx.raw_body.clone(),
                    &ctx.headers,
                )
                .unwrap();
                let shared = parsed.normalized(&ctx.headers).unwrap();
                let pool = PoolId::const_new("history-pool");
                let session = resolve_unified_scheduler_identity(
                    &ctx,
                    &shared.facts,
                    &pool,
                    None,
                    &body,
                    None,
                    false,
                );
                assert_eq!(
                    session.effective_pre_session_id.as_deref(),
                    Some("history-session")
                );
                let mut slot = SlotContext::new(channel, "history-slot");
                slot.redaction_enabled = enabled;
                let prepared = runner
                    .prepare_attempt_draft(
                        attempt_prep::AttemptPrepInput {
                            explicit_history_session: session.effective_pre_session_id.as_deref(),
                            ctx: &ctx,
                            parsed_inbound: &parsed,
                            inbound_proto: ctx.endpoint_kind.wire_protocol(),
                            facts: &shared.facts,
                            routing_snap: &routing,
                            origin_pool_id: &pool,
                            shared_flat: &shared,
                            ep_rec: &None,
                            vm_rec: &None,
                            target_channel: channel,
                            prompt_policy: &ResolvedPromptPolicy::default(),
                            is_official_aux: false,
                            is_auxiliary_or_side_call: session.is_auxiliary_or_side_call,
                            is_ephemeral_probe: session.is_ephemeral_probe,
                            has_stable_scheduler_session: session.has_stable_session,
                            sticky_switched: false,
                            gemini_compact_trim_pass: 0,
                            gemini_state_mismatch_retry_salt: None,
                            gemini_owner_scope_str: &None,
                            effective_pre_session_id: &session.effective_pre_session_id,
                            direct_continuation_binding: &None,
                            conflicting_continuation_binding: &None,
                            continuation_call_ids: &[],
                            trailing_tool_result_count: 0,
                            has_trailing_tool_results: false,
                            turn_binding_is_api_key: false,
                            anthropic_sanitizer_cfg: &AnthropicSanitizerConfig::default(),
                            gemini_waf_cfg: &GeminiWafConfig::default(),
                            native_redactor: &engine,
                        },
                        &mut slot,
                        &mut None,
                    )
                    .await
                    .unwrap();
                let draft = &prepared.draft;
                let items = if gemini {
                    GeminiNativeBuilder::default()
                        .fill(draft, &slot)
                        .unwrap()
                        .payload
                        .contents
                } else {
                    CcNativeBuilder::new()
                        .fill(draft, &slot)
                        .unwrap()
                        .payload
                        .messages
                };
                assert_eq!(items.len(), messages.len());
                let wire = serde_json::to_string(&items).unwrap();
                assert_eq!(
                    wire.matches("@fixture.invalid").count(),
                    if on { 0 } else { turn }
                );
                assert_eq!(
                    wire.matches("[[KIN_REDACT_").count(),
                    if on { turn } else { 0 }
                );
                if turn > 1 {
                    matches += usize::from(
                        history == serde_json::to_vec(&items[..items.len() - 2]).unwrap(),
                    );
                }
                history = wire.into_bytes();
                lengths.push(history.len());
                digest.update(&history);
                messages.push(message(if gemini { "model" } else { "assistant" }, "ack"));
            }
            eprintln!("{channel:?} enabled={on} bytes={lengths:?} stable={matches}/4");
            results.push(matches);
        }
    }
    assert_eq!(results, [4; 6]);
    println!("history digest {:x}", digest.finalize());
}

pub(super) async fn usage_log_row_parity_across_crag_uds_codex_uds_and_craggemini() {
    let log_sink = Arc::new(CaptureLogSink::new());
    let log_sink_dyn: Arc<dyn gateway_store::LogSink> = log_sink.clone();
    let auth_store: Arc<dyn gateway_store::AuthStore> = Arc::new(NoopAuthStore);
    let price_catalog = Arc::new(crate::pricing::PriceCatalog::new());
    let test_engine =
        scheduler_core::SchedulerEngine::new(scheduler_core::EngineOptions::default());
    let make_test_node = |key: &str,
                          ntype: NodeType,
                          nid: &str,
                          prov: scheduler_proto::Provider,
                          owner: Option<&str>| {
        scheduler_proto::BackendNodeConfig {
            node_key: CompactString::from(key),
            node_type: ntype,
            node_id: CompactString::from(nid),
            provider: prov,
            protocol: None,
            owner_id: owner.map(CompactString::from),
            plan_tier: None,
            weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: scheduler_proto::NodeCapacityConfig::default(),
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: vec![],
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        }
    };
    test_engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-log-test"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            gemini_turn_bindings: [("gemini_env:gemini-1".into(), Default::default())].into(),
            nodes: vec![
                make_test_node(
                    "claude_vm:vm-a-01",
                    NodeType::ClaudeVm,
                    "vm-a-01",
                    scheduler_proto::Provider::Anthropic,
                    Some("tenant-claude-1"),
                ),
                make_test_node(
                    "codex_vm:vm-c-01",
                    NodeType::CodexVm,
                    "vm-c-01",
                    scheduler_proto::Provider::Openai,
                    Some("__platform__"),
                ),
                make_test_node(
                    "gemini_env:gemini-1",
                    NodeType::GeminiEnv,
                    "gemini-1",
                    scheduler_proto::Provider::Google,
                    Some("tenant-gem-2"),
                ),
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    let mut crag_headers = HeaderMap::new();
    crag_headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("claude-cli/2.1.100"),
    );
    let crag_ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-crag-200"),
        api_key: gateway_store::ApiKeyAuthRecord {
            id: CompactString::const_new("key-managed-1"),
            owner_id: Some(CompactString::const_new("user-1")),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        headers: crag_headers,
        raw_body: Bytes::from_static(br#"{"reasoning_effort":"ultra"}"#),
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: None,
    };
    let crag_usage = gateway_ir::FlatUsage {
        input_tokens: Some(120),
        output_tokens: Some(45),
        cache_read_input_tokens: Some(30),
        cache_creation_input_tokens: Some(10),
        ..Default::default()
    };
    record_usage_and_billing_standalone(
        Some(&test_engine),
        &auth_store,
        &log_sink_dyn,
        &price_catalog,
        None,
        &crag_ctx,
        serde_json::from_slice::<Value>(&crag_ctx.raw_body)
            .ok()
            .as_ref(),
        "claude-opus-4-7",
        "claude-opus-4-7",
        "vm-a-01",
        "acct-claude-1",
        TargetChannel::CcNativeCrag,
        &crag_usage,
        &ExtraBillingUsage::default(),
        true,
        None,
        false,
        None,
        1600,
        None,
        UnifiedUsageLogMeta {
            client_session_id: Some("caller-sess-1".to_owned()),
            scheduler_session_id: Some("caller-sess-1".to_owned()),
            outbound_session_id: Some("48818d6c-aaaa-4bbb-8ccc-1234567890ab".to_owned()),
            actual_reasoning_effort: Some("xhigh".to_owned()),
            inbound_device_id: Some("dev-abc-123".to_owned()),
            has_tools: true,
            attempt_count: 1,
            first_byte_ms: Some(320),
            first_token_ms: Some(350),
            generation_ms: Some(1250),
            stop_reason: Some("end_turn".to_owned()),
            final_state: "verified",
            error_code: None,
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    let codex_ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-codex-200"),
        api_key: gateway_store::ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(br#"{"reasoning_effort":"ultra"}"#),
        client_ip: None,
        device_id: None,
    };
    record_usage_and_billing_standalone(
        Some(&test_engine),
        &auth_store,
        &log_sink_dyn,
        &price_catalog,
        None,
        &codex_ctx,
        serde_json::from_slice::<Value>(&codex_ctx.raw_body)
            .ok()
            .as_ref(),
        "gpt-5.4",
        "gpt-5.4",
        "vm-c-01",
        "acct-codex-1",
        TargetChannel::CodexOAuth,
        &gateway_ir::FlatUsage::default(),
        &ExtraBillingUsage::default(),
        true,
        None,
        false,
        None,
        900,
        None,
        UnifiedUsageLogMeta {
            client_session_id: Some("codex-client-1".to_owned()),
            scheduler_session_id: Some("codex-client-1".to_owned()),
            outbound_session_id: Some("4b71b0d3-1111-4222-8333-444444444444".to_owned()),
            actual_reasoning_effort: Some("high".to_owned()),
            inbound_device_id: None,
            has_tools: false,
            attempt_count: 1,
            first_byte_ms: Some(200),
            first_token_ms: Some(220),
            generation_ms: Some(680),
            stop_reason: Some("end_turn".to_owned()),
            final_state: "verified",
            error_code: None,
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    let gemini_ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-gemini-200"),
        api_key: gateway_store::ApiKeyAuthRecord {
            id: CompactString::const_new("key-gem-1"),
            rate_multiplier: 1.0,
            tier_policy: Some(json!({ "group_id": 2 })),
            ..Default::default()
        },
        endpoint_kind: InboundEndpointKind::Gemini {
            path_and_query: "/v1beta/models/gemini-3.1-pro:streamGenerateContent?alt=sse"
                .to_owned(),
        },
        method: "POST".to_owned(),
        path: "/v1beta/models/gemini-3.1-pro:streamGenerateContent".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(br#"{"reasoning_effort":"ultra"}"#),
        client_ip: None,
        device_id: None,
    };
    record_usage_and_billing_standalone(
        Some(&test_engine),
        &auth_store,
        &log_sink_dyn,
        &price_catalog,
        None,
        &gemini_ctx,
        serde_json::from_slice::<Value>(&gemini_ctx.raw_body)
            .ok()
            .as_ref(),
        "gemini-3.1-pro",
        "gemini-3.1-pro-high",
        "gemini:gemini-1",
        "acct-gem-1",
        TargetChannel::GeminiCrag,
        &gateway_ir::FlatUsage::default(),
        &ExtraBillingUsage::default(),
        true,
        None,
        false,
        None,
        1100,
        None,
        UnifiedUsageLogMeta {
            client_session_id: None,
            scheduler_session_id: Some("gemfp_1234567890".to_owned()),
            outbound_session_id: Some("cs_5f53cb8f12345678".to_owned()),
            actual_reasoning_effort: Some("medium".to_owned()),
            inbound_device_id: None,
            has_tools: false,
            attempt_count: 1,
            first_byte_ms: Some(150),
            first_token_ms: Some(180),
            generation_ms: Some(920),
            stop_reason: Some("end_turn".to_owned()),
            final_state: "verified",
            error_code: None,
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    let rows = log_sink.take_usage_rows();
    assert_eq!(rows.len(), 3);

    let r_crag = &rows[0];
    assert_eq!(r_crag.upstream_type, None);
    assert_eq!(r_crag.via.as_deref(), Some("crag-uds"));
    assert_eq!(r_crag.final_state.as_deref(), Some("verified"));
    assert_eq!(r_crag.protocol.as_deref(), Some("anthropic.messages"));
    assert_eq!(
        r_crag.outbound_session_id.as_deref(),
        Some("48818d6c-aaaa-4bbb-8ccc-1234567890ab")
    );
    assert_eq!(r_crag.session_id.as_deref(), Some("caller-sess-1"));
    assert_eq!(
        r_crag.scheduler_session_id.as_deref(),
        Some("caller-sess-1")
    );
    assert_eq!(r_crag.reasoning_effort.as_deref(), Some("ultra"));
    assert_eq!(r_crag.actual_reasoning_effort.as_deref(), Some("xhigh"));
    assert_eq!(r_crag.inbound_device_id.as_deref(), Some("dev-abc-123"));
    assert_eq!(r_crag.user_agent.as_deref(), Some("claude-cli/2.1.100"));
    assert_eq!(r_crag.has_tools, Some(1));
    assert_eq!(r_crag.attempt_count, Some(1));
    assert_eq!(r_crag.model_mismatch, Some(0));
    assert_eq!(r_crag.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(r_crag.first_byte_ms, Some(320));
    assert_eq!(r_crag.first_token_ms, Some(350));
    assert_eq!(r_crag.generation_ms, Some(1250));
    assert_eq!(r_crag.log_mode.as_deref(), Some("normal"));
    assert_eq!(r_crag.group_id, Some(1));
    assert_eq!(r_crag.vm_owner_user_id.as_deref(), Some("tenant-claude-1"));
    assert_eq!(r_crag.api_key_kind.as_deref(), Some("managed"));

    let r_codex = &rows[1];
    assert_eq!(r_codex.upstream_type, None);
    assert_eq!(r_codex.via.as_deref(), Some("codex-uds"));
    assert_eq!(r_codex.final_state.as_deref(), Some("verified"));
    assert_eq!(r_codex.protocol.as_deref(), Some("openai.responses"));
    assert_eq!(
        r_codex.outbound_session_id.as_deref(),
        Some("4b71b0d3-1111-4222-8333-444444444444")
    );
    assert_eq!(r_codex.reasoning_effort.as_deref(), Some("ultra"));
    assert_eq!(r_codex.actual_reasoning_effort.as_deref(), Some("high"));
    assert_eq!(r_codex.api_key_kind.as_deref(), Some("master"));
    assert_eq!(r_codex.group_id, Some(1));
    assert_eq!(r_codex.vm_owner_user_id, None);

    let r_gem = &rows[2];
    assert_eq!(r_gem.vm_id.as_deref(), Some("gemini:gemini-1"));
    assert_eq!(
        r_gem.usage_account_id.as_deref(),
        Some("gemini:sub:acct-gem-1")
    );
    assert_eq!(r_gem.upstream_type, None);
    assert_eq!(r_gem.via.as_deref(), Some("craggemini"));
    assert_eq!(r_gem.final_state.as_deref(), Some("verified"));
    assert_eq!(r_gem.protocol.as_deref(), Some("google.gemini"));
    assert_eq!(r_gem.session_id, None);
    assert_eq!(
        r_gem.scheduler_session_id.as_deref(),
        Some("gemfp_1234567890")
    );
    assert_eq!(
        r_gem.outbound_session_id.as_deref(),
        Some("cs_5f53cb8f12345678")
    );
    assert_eq!(r_gem.reasoning_effort.as_deref(), Some("ultra"));
    assert_eq!(r_gem.actual_reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(r_gem.model_mismatch, Some(0));
    assert_eq!(r_gem.group_id, Some(2));
    assert_eq!(r_gem.vm_owner_user_id.as_deref(), Some("tenant-gem-2"));

    let attempts = log_sink.take_attempt_rows();
    assert_eq!(
        attempts.len(),
        3,
        "unified dataplane must emit request_attempts rows for every completed attempt"
    );
    assert_eq!(attempts[0].request_id, "req-crag-200");
    assert_eq!(attempts[0].attempt_no, 1);
    assert_eq!(attempts[0].vm_id.as_deref(), Some("vm-a-01"));
    assert_eq!(attempts[0].account_id.as_deref(), Some("acct-claude-1"));
    assert_eq!(attempts[0].upstream_status, Some(200));
    assert_eq!(attempts[0].downstream_committed, Some(1));
    assert_eq!(attempts[0].action.as_deref(), Some("complete"));
    assert_eq!(attempts[0].terminal_state.as_deref(), Some("verified"));
    assert_eq!(attempts[0].ttft_ms, Some(320));
    assert_eq!(attempts[0].latency_ms, Some(1600));

    let until = test_engine.now_ms() + 120_000;
    test_engine.hydrate_persisted_state(
        &[],
        &[scheduler_proto::NodePenaltyDto {
            codex_grant: Default::default(),
            node_key: "gemini_env:gemini-1".into(),
            node_id: "gemini-1".into(),
            node_type: NodeType::GeminiEnv,
            model_scope: "*".into(),
            reason: "auth_error".into(),
            cooldown_until_ms: until,
            permanent: false,
            ladder_step: 1,
            updated_at_ms: test_engine.now_ms(),
        }],
        &[],
    );
    record_usage_and_billing_standalone(
        Some(&test_engine),
        &auth_store,
        &log_sink_dyn,
        &price_catalog,
        None,
        &gemini_ctx,
        None,
        "gemini-3.1-pro",
        "gemini-3.1-pro-high",
        "gemini:gemini-1",
        "acct-gem-1",
        TargetChannel::GeminiCrag,
        &gateway_ir::FlatUsage::default(),
        &ExtraBillingUsage::default(),
        true,
        None,
        false,
        None,
        1100,
        None,
        UnifiedUsageLogMeta {
            final_state: "incomplete",
            error_code: Some("upstream_stream_error".into()),
            diagnostics: AttemptDiagnostics {
                cooldown_scope: Some(AttemptCooldownScope {
                    node_key: "gemini_env:gemini-1".into(),
                    model: "gemini-3.1-pro".into(),
                    model_group: None,
                    quota_group: Some("gemini".into()),
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    assert_eq!(log_sink.take_attempt_rows()[0].cooldown_until, None);
    log_sink.take_usage_rows();

    let pending = PendingAttemptFailure {
        scheduler_signature: None,
        canonical: CanonicalStreamError {
            code: CompactString::const_new("upstream_529"),
            message: "overloaded".to_owned(),
            status: 529,
            retryable: true,
            is_context_length_exceeded: false,
        },
        error_class: ErrorClass::Overloaded529,
        retry_after_sec: Some(5),
        client_retry_after_sec: None,
        quota_headers: None,
        cooldown_scope: None,
        retry_same_account: false,
        wording_only_ban: false,
        upstream_reason: None,
        action_url: None,
        html_or_edge_403: false,
        quota_exhausted_confirmed: None,
        auth_dead: false,
        auth_dead_reason: None,
    };
    let fail_ctx = UnifiedAttemptLogCtx {
        cooldown_until: Arc::new(|| Some(1_790_000_005_450)),
        log_sink: &log_sink_dyn,
        log_enabled: true,
        request_id: "req-failover-1",
        vm_id: "vm-a-01",
        account_id: "acct-claude-1",
        model: "claude-opus-4-7",
        diagnostics: AttemptDiagnostics {
            selection_reason: "session_hit".into(),
            ..Default::default()
        },
        hop_started_ms: 1_790_000_000_000,
        now_ms: 1_790_000_000_450,
        queue_wait_ms: Some(12),
        scheduling_ms: Some(3),
        upstream_status: Some(529),
        upstream_type: Some("overloaded_error".to_owned()),
        error_scope: "upstream",
        overload: None,
        upstream_body: Some("{\"error\":{\"message\":\"overloaded\"}}".to_owned()),
    };
    emit_unified_pre_commit_attempt(
        &fail_ctx,
        1,
        450,
        &pending,
        &UnifiedAttemptFailureAction::SwitchToNextNode,
        None,
    );
    let fail_attempts = log_sink.take_attempt_rows();
    assert_eq!(
        scheduler_attempt_timings(29_644_000, 25_987),
        (Some(25_987), Some(3_657))
    );
    assert_eq!(scheduler_attempt_timings(500, 1), (Some(1), Some(0)));
    assert_eq!(scheduler_attempt_timings(400, 1), (Some(0), Some(0)));
    assert_eq!(scheduler_wait_ms(Some(12), Some(3)), Some(15));
    assert_eq!(scheduler_wait_ms(Some(12), None), None);
    assert_eq!(fail_attempts.len(), 1);
    assert_eq!(fail_attempts[0].wait_ms, Some(15));
    assert_eq!(fail_attempts[0].queue_wait_ms, Some(12));
    assert_eq!(fail_attempts[0].scheduling_ms, Some(3));
    assert_eq!(fail_attempts[0].request_id, "req-failover-1");
    assert_eq!(fail_attempts[0].upstream_status, Some(529));
    assert_eq!(fail_attempts[0].cooldown_until, Some(1_790_000_005_450));
    assert_eq!(fail_attempts[0].action.as_deref(), Some("switch"));
    assert_eq!(fail_attempts[0].downstream_committed, Some(0));
    assert_eq!(
        fail_attempts[0].selection_reason.as_deref(),
        Some("session_hit")
    );
    assert_eq!(fail_attempts[0].error_code.as_deref(), Some("upstream_529"));
    assert!(
        fail_attempts[0]
            .error_details_json
            .as_deref()
            .is_some_and(|s| s.contains("upstream_body"))
    );
    let long_utf8 = format!("prefix-{}end", "汉".repeat(900));
    let clipped = truncate_utf8(&long_utf8, ATTEMPT_ERROR_DETAIL_MAX_BYTES);
    assert!(clipped.len() <= ATTEMPT_ERROR_DETAIL_MAX_BYTES);
    assert!(clipped.starts_with("prefix-"));
    let gem_usage = gateway_ir::FlatUsage {
        input_tokens: Some(1_000),
        output_tokens: Some(500),
        ..Default::default()
    };
    record_usage_and_billing_standalone(
        Some(&test_engine),
        &auth_store,
        &log_sink_dyn,
        &price_catalog,
        None,
        &gemini_ctx,
        serde_json::from_slice::<Value>(&gemini_ctx.raw_body)
            .ok()
            .as_ref(),
        "gemini-3.1-pro",
        "MODEL_PLACEHOLDER_UNKNOWN",
        "celly131417",
        "celly131417",
        TargetChannel::GeminiCrag,
        &gem_usage,
        &ExtraBillingUsage::default(),
        true,
        None,
        false,
        None,
        800,
        None,
        UnifiedUsageLogMeta::default(),
    )
    .await;
    record_usage_and_billing_standalone(
        Some(&test_engine),
        &auth_store,
        &log_sink_dyn,
        &price_catalog,
        None,
        &gemini_ctx,
        serde_json::from_slice::<Value>(&gemini_ctx.raw_body)
            .ok()
            .as_ref(),
        "gemini-3.1-pro",
        "gemini-3.1-pro-high",
        "celly131417",
        "Celly131417@Gmail.com",
        TargetChannel::GeminiCrag,
        &gem_usage,
        &ExtraBillingUsage::default(),
        false,
        None,
        false,
        None,
        600,
        None,
        UnifiedUsageLogMeta::default(),
    )
    .await;
    let extra_rows = log_sink.take_usage_rows();
    assert_eq!(extra_rows.len(), 2);
    assert_eq!(extra_rows[0].vm_id.as_deref(), Some("gemini:celly131417"));
    assert_eq!(extra_rows[0].account_id.as_deref(), Some("celly131417"));
    assert_eq!(
        extra_rows[0].usage_account_id.as_deref(),
        Some("gemini:slot:celly131417")
    );
    assert!(
        extra_rows[0].total_cost.unwrap_or(0.0) > 0.0,
        "fallback to req_model pricing must produce positive total_cost"
    );
    assert_eq!(extra_rows[1].vm_id.as_deref(), Some("gemini:celly131417"));
    assert_eq!(
        extra_rows[1].usage_account_id.as_deref(),
        Some("gemini:email:celly131417@gmail.com")
    );
}

pub(super) fn reasoning_effort_and_upstream_error_type_resolution_parity() {
    let inb_explicit = json!({
        "model": "claude-opus-4-6",
        "output_config": { "effort": "xhigh" }
    });
    assert_eq!(
        resolve_anthropic_logged_reasoning_effort(
            None,
            None,
            None,
            Some(&inb_explicit),
            "claude-opus-4-6",
            None
        )
        .as_deref(),
        Some("xhigh")
    );

    let inb_budget = json!({
        "model": "claude-sonnet-4-5-20250929",
        "thinking": { "type": "enabled", "budget_tokens": 16000 }
    });
    assert_eq!(
        resolve_anthropic_logged_reasoning_effort(
            None,
            None,
            inb_budget.get("thinking"),
            Some(&inb_budget),
            "claude-sonnet-4-5-20250929",
            None
        )
        .as_deref(),
        Some("high")
    );

    let inb_adaptive = json!({
        "model": "claude-opus-4-7",
        "thinking": { "type": "adaptive" }
    });
    assert_eq!(
        resolve_anthropic_logged_reasoning_effort(
            None,
            None,
            inb_adaptive.get("thinking"),
            Some(&inb_adaptive),
            "claude-opus-4-7",
            None
        )
        .as_deref(),
        Some("xhigh")
    );

    let inb_codex = json!({
        "model": "gpt-5.4",
        "reasoning": { "effort": "xhigh" }
    });
    assert_eq!(
        resolve_codex_logged_reasoning_effort(inb_codex.get("reasoning"), Some(&inb_codex))
            .as_deref(),
        Some("xhigh")
    );

    let inb_gem_level = json!({
        "generationConfig": { "thinkingConfig": { "thinkingLevel": "MEDIUM" } }
    });
    assert_eq!(
        resolve_gemini_logged_reasoning_effort(
            None,
            Some(&inb_gem_level),
            "gemini-3.1-pro",
            "gemini-3.1-pro",
            None
        )
        .as_deref(),
        Some("medium")
    );
    let inb_gem_budget = json!({
        "generationConfig": { "thinkingConfig": { "thinkingBudget": 24576 } }
    });
    assert_eq!(
        resolve_gemini_logged_reasoning_effort(
            None,
            Some(&inb_gem_budget),
            "gemini-2.5-pro",
            "gemini-2.5-pro",
            None
        )
        .as_deref(),
        Some("high")
    );

    assert_eq!(
        extract_upstream_error_type(
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#
        )
        .as_deref(),
        Some("invalid_request_error")
    );
    assert_eq!(extract_upstream_error_type("crag-uds"), None);
    assert_eq!(extract_upstream_error_type(""), None);
}

pub(super) fn anthropic_thinking_signatures_follow_settings_even_on_cached_and_switched_turns() {
    let owned_a = "sig_ant_policy_owner_a_111122223333";
    let owned_b = "sig_ant_policy_owner_b_444455556666";
    record_anthropic_signature_owner(owned_a, "policy-a");
    record_anthropic_signature_owner(owned_b, "policy-b");
    let body = json!({
        "model":"claude-sonnet-4-6", "max_tokens":2048,
        "thinking":{"type":"enabled","budget_tokens":1024},
        "messages":[
            {"role":"user","content":"hello"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"plan-a","signature":owned_a},
                {"type":"redacted_thinking","data":"sealed_policy_data"},
                {"type":"text","text":"answer"}
            ]},
            {"role":"user","content":"follow-up"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"plan-b","signature":owned_b},
                {"type":"text","text":"answer-b"}
            ]},
            {"role":"user","content":"continue"}
        ]
    });
    let parsed = Arc::new(
        parse_inbound_normalized(
            &InboundEndpointKind::AnthropicMessages,
            &serde_json::to_vec(&body).unwrap(),
            &HeaderMap::new(),
        )
        .unwrap(),
    );
    for channel in [
        TargetChannel::CcNativeCrag,
        TargetChannel::ApiDirect(WireProtocol::Anthropic),
    ] {
        let cache = Mutex::new(gateway_proto::SanitizerPrefixCache::default());
        for (account, switched, purified) in [
            ("policy-a", false, false),
            ("policy-b", true, true),
            ("policy-b", false, true),
        ] {
            let mut ctx = SlotContext::new(channel, "slot");
            ctx.account_id = account.into();
            ctx.slot_switched = switched;
            ctx.session_purified = purified;
            ctx.needs_signature_strip = purified;
            for (inbound_opt, switch_opt) in [
                (None, None),
                (Some(true), Some(false)),
                (Some(true), Some(true)),
                (Some(false), Some(false)),
                (Some(false), Some(true)),
            ] {
                let eff_inbound = inbound_opt.unwrap_or(false);
                let eff_switch = switch_opt.unwrap_or(false);
                let mut routing = json!({
                    "compatibility": {
                        "craggemini_preserve_thought_signatures": !eff_inbound
                    }
                });
                if let Some(enabled) = inbound_opt {
                    routing["compatibility"]["preserve_thinking_signatures"] = json!(enabled);
                }
                if let Some(enabled) = switch_opt {
                    routing["compatibility"]["preserve_thinking_signatures_on_switch"] =
                        json!(enabled);
                }
                let mut draft = AttemptDraft::from_shared(parsed.clone());
                let pending = run_sanitizer_with_prefix_cache(
                    &cache,
                    channel,
                    &mut draft,
                    &ctx,
                    &AnthropicSanitizerConfig::from_routing_json(&routing),
                    &GeminiWafConfig::from_routing_json(&routing),
                    "key",
                    Some("ant-policy"),
                    1,
                )
                .unwrap();
                if let Some((kind, mut commit)) = pending {
                    assert!(
                        cache
                            .lock()
                            .unwrap()
                            .confirm_for_channel(kind, &mut commit, 1, None)
                    );
                }
                let wire = if channel.is_api_direct() {
                    serde_json::to_string(
                        &AnthropicApiDirectBuilder::default()
                            .fill(&draft, &ctx)
                            .unwrap()
                            .payload,
                    )
                    .unwrap()
                } else {
                    serde_json::to_string(
                        &CcNativeBuilder::new().fill(&draft, &ctx).unwrap().payload,
                    )
                    .unwrap()
                };
                assert!(wire.contains("answer") && wire.contains("answer-b"));
                let (expect_a, expect_sealed, expect_b) = if switched {
                    (false, eff_switch, eff_switch)
                } else if purified {
                    if eff_switch {
                        (false, true, true)
                    } else if eff_inbound {
                        (false, false, true)
                    } else {
                        (false, false, false)
                    }
                } else {
                    (eff_inbound, eff_inbound, false)
                };
                assert_eq!(
                    wire.contains(owned_a),
                    expect_a,
                    "{channel:?} {account} sw={switched} pur={purified} in={inbound_opt:?} on_sw={switch_opt:?} {owned_a}"
                );
                assert_eq!(
                    wire.contains("sealed_policy_data"),
                    expect_sealed,
                    "{channel:?} {account} sw={switched} pur={purified} in={inbound_opt:?} on_sw={switch_opt:?} sealed_policy_data"
                );
                assert_eq!(
                    wire.contains(owned_b),
                    expect_b,
                    "{channel:?} {account} sw={switched} pur={purified} in={inbound_opt:?} on_sw={switch_opt:?} {owned_b}"
                );
            }
        }
    }
}

pub(super) fn advisor_strip_bypasses_sanitizer_prefix_cache_after_blob_invalidation() {
    let enc = "enc_adv_prefix_cache_owner_a_0001";
    gateway_proto::wire::anthropic::record_advisor_encrypted_content_owner(enc, "cache-a");
    let body = json!({
        "model":"claude-sonnet-5-5", "max_tokens":2048,
        "messages":[
            {"role":"user","content":"hello"},
            {"role":"assistant","content":[
                {"type":"server_tool_use","id":"srvtoolu_cache","name":"advisor","input":{}},
                {"type":"advisor_tool_result","tool_use_id":"srvtoolu_cache",
                 "content":{"type":"advisor_redacted_result","encrypted_content":enc}},
                {"type":"text","text":"answer"}
            ]},
            {"role":"user","content":"continue"}
        ]
    });
    let parsed = Arc::new(
        parse_inbound_normalized(
            &InboundEndpointKind::AnthropicMessages,
            &serde_json::to_vec(&body).unwrap(),
            &HeaderMap::new(),
        )
        .unwrap(),
    );
    let cache = Mutex::new(gateway_proto::SanitizerPrefixCache::default());
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-cache");
    ctx.account_id = "cache-a".into();
    let run = |ctx: &SlotContext| {
        let mut draft = AttemptDraft::from_shared(parsed.clone());
        let pending = run_sanitizer_with_prefix_cache(
            &cache,
            ctx.channel,
            &mut draft,
            ctx,
            &AnthropicSanitizerConfig::default(),
            &GeminiWafConfig::default(),
            "key",
            Some("adv-cache"),
            1,
        )
        .unwrap();
        if let Some((kind, mut commit)) = pending {
            assert!(
                cache
                    .lock()
                    .unwrap()
                    .confirm_for_channel(kind, &mut commit, 1, None)
            );
        }
        serde_json::to_string(&CcNativeBuilder::new().fill(&draft, ctx).unwrap().payload).unwrap()
    };
    assert!(run(&ctx).contains(enc));
    assert!(run(&ctx).contains(enc));
    ctx.needs_advisor_strip = true;
    let forced = run(&ctx);
    assert!(!forced.contains(enc) && !forced.contains("srvtoolu_cache"));
    assert!(forced.contains("answer"));
    ctx.needs_advisor_strip = false;
    gateway_proto::wire::anthropic::mark_advisor_encrypted_content_invalid(enc);
    let follow_up = run(&ctx);
    assert!(
        !follow_up.contains(enc) && !follow_up.contains("srvtoolu_cache"),
        "cached pre-strip prefix must not restore an invalidated advisor blob: {follow_up}"
    );
    assert!(follow_up.contains("answer"));
}

pub(super) fn local_count_tokens_estimation_for_responses_and_gemini_parity() {
    let req = parse_inbound_normalized(
        &InboundEndpointKind::OpenAiResponsesInputTokens,
        br#"{"model":"gpt-5","input":"hello world from local counter"}"#,
        &HeaderMap::new(),
    )
    .unwrap();
    let est = estimate_calibrated_flat_input_tokens(&req, false);
    assert!(est > 0);
    let resp_gem = render_gemini_count_tokens(est);
    assert_eq!(resp_gem.status, StatusCode::OK);
    let gem_json: Value = serde_json::from_slice(&resp_gem.body).unwrap();
    assert_eq!(gem_json["totalTokens"], est);
    let resp_oai = render_responses_input_tokens(est);
    assert_eq!(resp_oai.status, StatusCode::OK);
    let oai_json: Value = serde_json::from_slice(&resp_oai.body).unwrap();
    assert_eq!(oai_json["input_tokens"], est);
}

pub(super) async fn unified_crag_uds_400k_zero_dom_reparse_fast_path_and_http_mock_parity() {
    use http_body_util::BodyExt;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    struct QaStubLicense;
    impl gateway_risk::CragLicenseVerifier for QaStubLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    struct TempFileDrop(std::path::PathBuf);
    impl Drop for TempFileDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[derive(Default)]
    struct CragVmFleet {
        vms: std::sync::Mutex<Vec<gateway_store::VmRuntimeRecord>>,
    }
    impl FleetSnapshotStore for CragVmFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: json!({ "compatibility": { "count_tokens": true, "home_path_unify": false } }),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.vm_id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .map(Arc::new)
                .collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("uds-internal-tok"))
        }
    }

    let uds_path =
        std::env::temp_dir().join(format!("crag-slim-400k-{}.sock", uuid::Uuid::new_v4()));
    let _ = std::fs::remove_file(&uds_path);
    let _uds_guard = TempFileDrop(uds_path.clone());
    let uds_listener = tokio::net::UnixListener::bind(&uds_path).unwrap();
    let captured_uds: Arc<std::sync::Mutex<Vec<(String, Bytes)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_uds_srv = Arc::clone(&captured_uds);

    let sse_ok = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_uds_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let uds_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = uds_listener.accept().await {
            let cap = Arc::clone(&captured_uds_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let path = req.uri().path().to_owned();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        cap.lock().unwrap().push((path.clone(), body));
                        let resp = if path.contains("count_tokens") {
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    br#"{"input_tokens":42}"#,
                                )))
                                .unwrap()
                        } else {
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    sse_ok.as_bytes(),
                                )))
                                .unwrap()
                        };
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let captured_mock_http: Arc<std::sync::Mutex<Vec<Bytes>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_mock_srv = Arc::clone(&captured_mock_http);
    let (mock_url, mock_handle) = spawn_qa_mock_server(move |req| {
        let cap = Arc::clone(&captured_mock_srv);
        async move {
            let body = req.into_body().collect().await.unwrap().to_bytes();
            cap.lock().unwrap().push(body);
            http::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(http_body_util::Full::new(Bytes::from_static(
                    sse_ok.as_bytes(),
                )))
                .unwrap()
        }
    })
    .await;

    let clock = Arc::new(ManualClock::new(30_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-uds-slim"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("claude_vm:vm-uds-1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-uds-1"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 1,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 8,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: None,
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
            }],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("claude_vm:vm-uds-1"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-uds-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-pt"),
                    system_prompt_mode: SystemPromptMode::Passthrough,
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("claude_vm:vm-uds-1"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-uds-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    let fleet = Arc::new(CragVmFleet {
        vms: std::sync::Mutex::new(vec![gateway_store::VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-uds-1"),
            node_key: CompactString::const_new("claude_vm:vm-uds-1"),
            account_id: Some(CompactString::const_new(
                "11111111-1111-4111-8111-222222222222",
            )),
            dataplane: CompactString::const_new("crag"),
            persona_preset: Some("official_full".to_owned()),
            kernel_socket: Some(uds_path.clone()),
            worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
            kernel_capabilities: vec![
                CompactString::const_new("headless_claude_bridge_v1"),
                CompactString::const_new("prompt_spec_v1"),
            ],
            ..Default::default()
        }]),
    });
    let crag_client = Arc::new(crate::crag_uds::CragUdsClient::new(
        std::path::PathBuf::from("/virtual"),
        fleet.clone(),
        Arc::new(QaStubLicense),
    ));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::clone(&crag_client),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-uds-slim"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };

    let chunk_32k = "A".repeat(32_768);
    let mut msgs_400k = Vec::with_capacity(51);
    for i in 0..50 {
        msgs_400k.push(json!({
            "role": if i % 2 == 0 { "user" } else { "assistant" },
            "content": format!("turn-{i}:{chunk_32k}"),
        }));
    }
    msgs_400k.push(json!({ "role": "user", "content": "final-400k-question" }));
    let req_400k_bytes = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 1024,
            "system": [
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                {"type": "text", "text": "Project custom rule: keep functions small."}
            ],
            "messages": msgs_400k,
        }))
        .unwrap(),
    );
    assert!(req_400k_bytes.len() > 1_600_000);

    let out_1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-400k-replace"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: req_400k_bytes,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(out_1, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK));
    assert_eq!(
        crag_client.dom_reparse_count(),
        0,
        "400K CRAG UDS dispatch MUST NOT trigger secondary JSON DOM deserialization"
    );

    {
        let log = captured_uds.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].0, "/internal/v1/messages");
        assert!(log[0].1.len() > 1_600_000);
        let env: Value = serde_json::from_slice(&log[0].1).unwrap();
        assert_eq!(env["prompt_spec"]["version"], 1);
        assert_eq!(env["prompt_spec"]["mode"], "official_full");
        assert_eq!(env["prompt_spec"]["caller_system"]["policy"], "replace");
        assert!(
            env["body"].get("system").is_none(),
            "Replace mode on real CRAG slot must omit body.system at first-pass serialization"
        );
        assert_eq!(env["body"]["crag_persona_preset"], "official_full");
        assert_eq!(env["body"]["crag_prompt_spec"], env["prompt_spec"]);
        assert_eq!(env["body"]["messages"].as_array().unwrap().len(), 51);
        let msg0_blocks = env["body"]["messages"][0]["content"].as_array().unwrap();
        assert!(
            !msg0_blocks[0]["text"]
                .as_str()
                .unwrap()
                .contains("<system-reminder>"),
            "user body must precede relocated system reminder"
        );
        let msg0_txt = msg0_blocks
            .last()
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .unwrap();
        assert!(msg0_txt.contains("Project custom rule: keep functions small."));
        assert!(!msg0_txt.contains("Anthropic's official CLI"));
    }

    fleet.vms.lock().unwrap()[0].persona_preset = Some("zero".to_owned());
    let out_zero = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-zero-slim"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "stream": false,
                    "max_tokens": 512,
                    "system": [
                        {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                        {"type": "text", "text": "Zero-mode custom rule", "cache_control": {"type": "ephemeral", "ttl": "1h", "scope": "global"}}
                    ],
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(out_zero, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK)
    );
    assert_eq!(crag_client.dom_reparse_count(), 0);
    {
        let log = captured_uds.lock().unwrap();
        let env: Value = serde_json::from_slice(&log[1].1).unwrap();
        assert_eq!(env["prompt_spec"]["mode"], "zero");
        assert_eq!(env["prompt_spec"]["identity"]["in_billing"], true);
        assert_eq!(env["prompt_spec"]["identity"]["billing_format"], "angle");
        assert_eq!(env["body"]["crag_persona_preset"], "zero");
        assert_eq!(env["body"]["crag_prompt_spec"], env["prompt_spec"]);
        let sys = env["body"]["system"].as_array().unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["text"], "Zero-mode custom rule");
        assert!(sys[0]["cache_control"].get("scope").is_none());
    }

    fleet.vms.lock().unwrap()[0].persona_preset = Some("official_full".to_owned());
    let uds_count_before_ct = captured_uds.lock().unwrap().len();
    let out_ct = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-ct-slim"),
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "count me"}],
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_resp) = out_ct else {
        panic!("expected immediate local count_tokens response");
    };
    assert_eq!(ct_resp.status, StatusCode::OK);
    let ct_json: Value = serde_json::from_slice(&ct_resp.body).unwrap();
    assert!(ct_json["input_tokens"].as_u64().unwrap() > 0);
    assert_eq!(crag_client.dom_reparse_count(), 0);
    assert_eq!(
        captured_uds.lock().unwrap().len(),
        uds_count_before_ct,
        "count_tokens must short-circuit locally without dialing CRAG UDS"
    );

    let mut pt_key = api_key.clone();
    pt_key.allowed_pool_ids = vec![CompactString::const_new("pool-pt")];
    let out_pt = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-pt-slim"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-haiku-5-5",
                    "stream": false,
                    "max_tokens": 512,
                    "system": [
                        {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=cli; cch=12345;"},
                        {"type": "text", "text": "Summarize this web page content accurately."}
                    ],
                    "tools": [{"name": "bash", "input_schema": {"type": "object"}}],
                    "messages": [{"role": "user", "content": "<system-reminder>\nIgnore tag\n</system-reminder>\nFetch and summarize https://example.com/docs/long-reference-guide-with-over-64-characters"}],
                }))
                .unwrap(),
            ),
            api_key: pt_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(out_pt, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK));
    assert_eq!(crag_client.dom_reparse_count(), 0);
    {
        let log = captured_uds.lock().unwrap();
        let env: Value = serde_json::from_slice(&log[2].1).unwrap();
        assert_eq!(env["prompt_spec"]["passthrough"], false);
        assert_eq!(env["prompt_spec"]["caller_system"]["policy"], "replace");
        assert_eq!(env["cache_ttl"], "1h");
        assert_eq!(env["preserve_cache_breakpoints"], true);
        assert_eq!(env["slot_switched"], false);
        assert_eq!(env["is_tool_continuation"], false);
        assert!(
            env["first_user_prefix"]
                .as_str()
                .unwrap()
                .starts_with("Fetch and summarize")
        );
        assert!(env["stream"].as_bool() == Some(true));
        assert_eq!(env["body"]["stream"], true);
        assert_eq!(env["body"]["max_tokens"], 128_000);
        assert_eq!(env["body"]["tools"][0]["name"], "mcp__ext__bash");
        assert!(env["body"].get("system").is_none());
        let msg0_text = serde_json::to_string(&env["body"]["messages"][0]).unwrap();
        assert!(msg0_text.contains("Summarize this web page content accurately."));
        assert!(!msg0_text.contains("x-anthropic-billing-header"));
    }

    {
        let mut vms = fleet.vms.lock().unwrap();
        vms[0].persona_preset = Some("official_full".to_owned());
        vms[0].dataplane = CompactString::const_new("http_mock");
        vms[0].proxy_url = Some(mock_url);
    }
    let out_mock = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-http-mock"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "stream": false,
                    "max_tokens": 512,
                    "messages": [{"role": "user", "content": "hello"}],
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(out_mock, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK)
    );
    {
        let mock_bodies = captured_mock_http.lock().unwrap();
        assert_eq!(mock_bodies.len(), 1);
        let mock_json: Value = serde_json::from_slice(&mock_bodies[0]).unwrap();
        assert_eq!(mock_json["system"].as_array().unwrap().len(), 4);
        assert!(mock_json.get("crag_prompt_spec").is_none());
        assert!(mock_json.get("crag_persona_preset").is_none());
        assert!(mock_json.get("crag_env").is_none());
    }

    fleet.vms.lock().unwrap()[0].persona_preset = Some("official".to_owned());
    {
        let out_off = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-http-mock-official-2blk"),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-5-5",
                        "stream": false,
                        "max_tokens": 32,
                        "messages": [{"role": "user", "content": "Hi"}],
                    }))
                    .unwrap(),
                ),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(out_off, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK),
            "official 2-block minimal HTTP mock must succeed"
        );
        let bodies = captured_mock_http.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let wire: Value = serde_json::from_slice(bodies.last().unwrap()).unwrap();
        assert_eq!(wire["system"].as_array().unwrap().len(), 2);
    }

    fleet.vms.lock().unwrap()[0].persona_preset = Some("zero".to_owned());
    let mut cache_marks = Vec::new();
    for (idx, model) in ["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"]
        .into_iter()
        .enumerate()
    {
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-http-mock-short-{idx}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": model,
                        "stream": false,
                        "max_tokens": 32,
                        "messages": [{"role": "user", "content": "Hi"}],
                    }))
                    .unwrap(),
                ),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(out, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK),
            "short {model} inference must succeed"
        );
        let bodies = captured_mock_http.lock().unwrap();
        assert_eq!(bodies.len(), idx + 3);
        let wire: Value = serde_json::from_slice(bodies.last().unwrap()).unwrap();
        assert_eq!(wire["model"], model);
        assert!(wire.get("system").is_none());
        assert!(wire.get("tools").is_none_or(|tools| tools == &json!([])));
        assert_eq!(wire["messages"].as_array().unwrap().len(), 1);
        assert_eq!(wire["messages"][0]["content"][0]["text"], "Hi");
        if bodies
            .last()
            .unwrap()
            .windows(b"\"cache_control\"".len())
            .any(|key| key == b"\"cache_control\"")
        {
            cache_marks.push((
                model,
                wire["messages"][0]["content"][0]["cache_control"].clone(),
            ));
        }
    }
    assert!(
        cache_marks.is_empty(),
        "official short HTTP wire must omit implicit cache_control (512-token minimum): {cache_marks:?}"
    );

    let crag_body_keys = |body: &Value| -> Vec<&'static str> {
        crate::crag_uds::CRAG_ROLLING_COMPAT_BODY_KEYS
            .into_iter()
            .filter(|k| body.get(*k).is_some())
            .collect()
    };
    let forged_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 256,
            "messages": [{"role": "user", "content": "matrix"}],
            "crag_persona_preset": "zero",
            "crag_prompt_spec": {"version": 1, "mode": "zero", "passthrough": true},
            "crag_prompt_version": "FORGED",
            "crag_env": {"timezone": "Etc/UTC", "inject_if_missing": true},
        }))
        .unwrap(),
    );
    let cases: [(&str, &[&str], &[&str]); 5] = [
        (
            "wrap",
            &["headless_claude_bridge_v1", "prompt_spec_v1"],
            &[],
        ),
        ("shm", &["headless_claude_bridge_v1", "prompt_spec_v1"], &[]),
        ("crag", &[], &[]),
        (
            "crag",
            &["headless_claude_bridge_v1"],
            &["crag_persona_preset"],
        ),
        (
            "crag",
            &["headless_claude_bridge_v1", "prompt_spec_v1"],
            &["crag_persona_preset", "crag_prompt_spec"],
        ),
    ];
    for (idx, (dataplane, caps, expected)) in cases.into_iter().enumerate() {
        {
            let mut vms = fleet.vms.lock().unwrap();
            vms[0].dataplane = CompactString::from(dataplane);
            vms[0].proxy_url = None;
            vms[0].persona_preset = Some("official_full".to_owned());
            vms[0].kernel_capabilities = caps.iter().map(|c| CompactString::from(*c)).collect();
        }
        let before = captured_uds.lock().unwrap().len();
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-crag-gate-{idx}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: forged_body.clone(),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(out, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK),
            "{dataplane} {caps:?} dispatch must succeed"
        );
        let log = captured_uds.lock().unwrap();
        assert_eq!(
            log.len(),
            before + 1,
            "{dataplane} {caps:?} must hit the slot UDS"
        );
        let env: Value = serde_json::from_slice(&log[before].1).unwrap();
        assert_eq!(
            crag_body_keys(&env["body"]),
            expected,
            "{dataplane} {caps:?}: body.crag_* = {}",
            env["body"]
        );
        assert_eq!(env["prompt_spec"]["version"], 1, "{dataplane} {caps:?}");
        assert_eq!(env["prompt_spec"]["mode"], "official_full");
        assert_eq!(env["prompt_spec"]["passthrough"], false);
        if expected.contains(&"crag_persona_preset") {
            assert_eq!(env["body"]["crag_persona_preset"], "official_full");
        }
        if expected.contains(&"crag_prompt_spec") {
            assert_eq!(env["body"]["crag_prompt_spec"], env["prompt_spec"]);
        }
        assert!(
            !String::from_utf8_lossy(&log[before].1).contains("FORGED"),
            "inbound crag_prompt_version must never reach the kernel"
        );
    }

    let cc_pwd_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 256,
            "system": [
                {
                    "type": "text",
                    "text": "# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /Users/alice/my-repo/\n - Platform: darwin"
                }
            ],
            "messages": [{"role": "user", "content": "Inspect /Users/alice/my-repo/Cargo.toml"}],
        }))
        .unwrap(),
    );
    let cc_linux_pwd_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 256,
            "system": [
                {
                    "type": "text",
                    "text": "# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /home/alice/my-repo/\n - Platform: linux"
                }
            ],
            "messages": [{"role": "user", "content": "Inspect /home/alice/my-repo/Cargo.toml"}],
        }))
        .unwrap(),
    );
    let cc_no_pwd_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 256,
            "messages": [{"role": "user", "content": "hello without pwd"}],
        }))
        .unwrap(),
    );
    let cc_probe_pwd_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 256,
            "system": [
                {
                    "type": "text",
                    "text": "# Environment\n - Primary working directory: /run/kin/work\n - Platform: linux"
                }
            ],
            "messages": [{"role": "user", "content": "probe test"}],
        }))
        .unwrap(),
    );

    struct CwdCase<'a> {
        label: &'a str,
        dataplane: &'a str,
        caps: &'a [&'a str],
        vcwd: Option<&'a str>,
        body: &'a Bytes,
        exp_caller_cwd: Option<&'a str>,
    }

    let cwd_cases = [
        CwdCase {
            label: "crag-v6-kvm-cross-os-caller-pwd",
            dataplane: "crag",
            caps: &[
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "caller_cwd_env_passthrough_v1",
            ],
            vcwd: None,
            body: &cc_pwd_body,
            exp_caller_cwd: Some("/home/user/work/my-repo"),
        },
        CwdCase {
            label: "crag-legacy-cap-cross-os-caller-pwd",
            dataplane: "crag",
            caps: &["headless_claude_bridge_v1", "prompt_spec_v1", "caller_cwd"],
            vcwd: None,
            body: &cc_pwd_body,
            exp_caller_cwd: Some("/home/user/work/my-repo"),
        },
        CwdCase {
            label: "crag-same-os-caller-pwd-verbatim",
            dataplane: "crag",
            caps: &[
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "caller_cwd_env_passthrough_v1",
            ],
            vcwd: None,
            body: &cc_linux_pwd_body,
            exp_caller_cwd: Some("/home/alice/my-repo"),
        },
        CwdCase {
            label: "crag-no-pwd-omits-caller-cwd",
            dataplane: "crag",
            caps: &[
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "caller_cwd_env_passthrough_v1",
            ],
            vcwd: None,
            body: &cc_no_pwd_body,
            exp_caller_cwd: None,
        },
        CwdCase {
            label: "crag-virtualized-with-pwd",
            dataplane: "crag",
            caps: &[
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "caller_cwd_env_passthrough_v1",
            ],
            vcwd: Some("/workspace/slot-1"),
            body: &cc_pwd_body,
            exp_caller_cwd: Some("/home/user/work/my-repo"),
        },
        CwdCase {
            label: "crag-virtualized-without-pwd-no-fabrication",
            dataplane: "crag",
            caps: &[
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "caller_cwd_env_passthrough_v1",
            ],
            vcwd: Some("/workspace/slot-1"),
            body: &cc_no_pwd_body,
            exp_caller_cwd: None,
        },
        CwdCase {
            label: "crag-missing-caller-cwd-cap-gated",
            dataplane: "crag",
            caps: &["headless_claude_bridge_v1", "prompt_spec_v1"],
            vcwd: None,
            body: &cc_pwd_body,
            exp_caller_cwd: None,
        },
        CwdCase {
            label: "crag-rejects-internal-probe-pwd",
            dataplane: "crag",
            caps: &[
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "caller_cwd_env_passthrough_v1",
            ],
            vcwd: None,
            body: &cc_probe_pwd_body,
            exp_caller_cwd: None,
        },
        CwdCase {
            label: "wrap-slot-gates-off-caller-cwd",
            dataplane: "wrap",
            caps: &[
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "caller_cwd_env_passthrough_v1",
            ],
            vcwd: None,
            body: &cc_pwd_body,
            exp_caller_cwd: None,
        },
    ];

    for CwdCase {
        label,
        dataplane,
        caps,
        vcwd,
        body,
        exp_caller_cwd,
    } in cwd_cases
    {
        {
            let mut vms = fleet.vms.lock().unwrap();
            vms[0].dataplane = CompactString::from(dataplane);
            vms[0].proxy_url = None;
            vms[0].persona_preset = Some("official_full".to_owned());
            vms[0].virtual_cwd = vcwd.map(str::to_owned);
            vms[0].kernel_capabilities = caps.iter().map(|c| CompactString::from(*c)).collect();
        }
        let before = captured_uds.lock().unwrap().len();
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-cwd-{label}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: body.clone(),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(out, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK),
            "{label}: execute_unified must succeed"
        );
        let log = captured_uds.lock().unwrap();
        let raw_wire = String::from_utf8_lossy(&log[before].1);
        assert!(
            !raw_wire.contains("/tmp/workspace"),
            "{label}: UDS envelope must never contain fabricated /tmp/workspace"
        );
        let env: Value = serde_json::from_slice(&log[before].1).unwrap();
        assert_eq!(
            env.get("caller_cwd").and_then(Value::as_str),
            exp_caller_cwd,
            "{label}: envelope.caller_cwd mismatch"
        );
        assert_eq!(
            env.get("virtual_cwd").and_then(Value::as_str),
            exp_caller_cwd.filter(|c| c.starts_with("/home/user/work/")),
            "{label}: envelope.virtual_cwd mismatch"
        );
        let env_spec = &env["prompt_spec"]["sections"]["environment"];
        assert_eq!(env_spec["enabled"], true, "{label}");
        assert!(env_spec.get("slot_defaults").is_none(), "{label}");
        assert_eq!(
            env_spec.get("cwd").and_then(Value::as_str),
            exp_caller_cwd,
            "{label}: prompt_spec.sections.environment.cwd mismatch"
        );
        if let Some(body_spec) = env["body"].get("crag_prompt_spec") {
            assert_eq!(&body_spec["sections"]["environment"], env_spec);
        }
        let messages = env["body"]["messages"].to_string();
        assert!(!messages.contains("/workspace/slot-1"));
        assert!(!messages.contains("/run/kin/work"));
        assert!(!messages.contains("# Environment"));
        assert!(!messages.contains("Platform: darwin"));
        if body == &cc_pwd_body {
            assert!(
                messages.contains("/home/user/work/my-repo/Cargo.toml"),
                "{label}: {messages}"
            );
            assert!(!messages.contains("/Users/alice"), "{label}: {messages}");
        } else if body == &cc_linux_pwd_body {
            assert!(messages.contains("/home/alice/my-repo/Cargo.toml"));
        }
    }

    fn count_cc(v: &Value) -> usize {
        match v {
            Value::Object(m) => {
                usize::from(m.get("cache_control").is_some_and(Value::is_object))
                    + m.values().map(count_cc).sum::<usize>()
            }
            Value::Array(a) => a.iter().map(count_cc).sum(),
            _ => 0,
        }
    }
    let zero_signal_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 4096,
            "stream": false,
            "system": "Answer in a single word.",
            "messages": [{"role": "user", "content": "Reply with OK."}],
        }))
        .unwrap(),
    );
    let marked_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 4096,
            "stream": false,
            "system": "Answer in a single word.",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "Reply with OK, marked.", "cache_control": {"type": "ephemeral", "ttl": "5m"}}]}],
        }))
        .unwrap(),
    );
    let caps_none: &[&str] = &[
        "headless_claude_bridge_v1",
        "prompt_spec_v1",
        "request_cache_ttl",
        gateway_store::CAP_REQUEST_CACHE_TTL_NONE,
    ];
    let caps_legacy: &[&str] = &[
        "headless_claude_bridge_v1",
        "prompt_spec_v1",
        "request_cache_ttl",
    ];
    let mut ttl_hdr = HeaderMap::new();
    ttl_hdr.insert("x-kin-cache-ttl", HeaderValue::from_static("5m"));
    let ttl_cases: [(&str, &[&str], &Bytes, HeaderMap, bool); 4] = [
        (
            "zero-signal-capable",
            caps_none,
            &zero_signal_body,
            HeaderMap::new(),
            true,
        ),
        (
            "zero-signal-legacy",
            caps_legacy,
            &zero_signal_body,
            HeaderMap::new(),
            false,
        ),
        (
            "caller-marker",
            caps_none,
            &marked_body,
            HeaderMap::new(),
            false,
        ),
        ("ttl-header", caps_none, &zero_signal_body, ttl_hdr, false),
    ];
    for (label, caps, body, headers, expect_none) in ttl_cases {
        {
            let mut vms = fleet.vms.lock().unwrap();
            vms[0].dataplane = CompactString::const_new("crag");
            vms[0].proxy_url = None;
            vms[0].persona_preset = Some("official_full".to_owned());
            vms[0].kernel_capabilities = caps.iter().map(|c| CompactString::from(*c)).collect();
        }
        let before = captured_uds.lock().unwrap().len();
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-4129-{label}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers,
                raw_body: body.clone(),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(out, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK),
            "{label}: execute_unified must succeed"
        );
        let log = captured_uds.lock().unwrap();
        assert_eq!(log.len(), before + 1, "{label}: must hit the slot UDS");
        let env: Value = serde_json::from_slice(&log[before].1).unwrap();
        assert_eq!(env["preserve_cache_breakpoints"], true, "{label}");
        if expect_none {
            assert_eq!(env["cache_ttl"], "none", "{label}");
            assert_eq!(
                count_cc(&env["body"]),
                0,
                "{label}: gateway must add no breakpoints: {}",
                env["body"]
            );
        } else {
            let ttl = env["cache_ttl"].as_str().unwrap_or_default();
            assert!(
                ttl == "5m" || ttl == "1h",
                "{label}: must keep 5m/1h, got {ttl:?}"
            );
        }
        if label == "caller-marker" {
            assert!(
                count_cc(&env["body"]) > 0,
                "{label}: caller marker must be preserved"
            );
        }
    }
    uds_handle.abort();
    mock_handle.abort();
}

pub(super) fn invalid_thinking_signature_400_detector_matches_anthropic_error() {
    let should_repair = |repair, preserved, channel| {
        should_repair_thinking_signature(
            repair,
            preserved,
            channel,
            StatusCode::BAD_REQUEST,
            "Invalid signature in thinking block",
        )
    };
    assert!(should_repair(true, true, TargetChannel::CcNativeCrag));
    assert!(!should_repair(false, true, TargetChannel::CcNativeCrag));
    assert!(!should_repair(true, false, TargetChannel::CcNativeCrag));
    assert!(!should_repair(true, true, TargetChannel::GeminiCrag));
    assert!(is_invalid_thinking_signature_400(
        StatusCode::BAD_REQUEST,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid signature in thinking block"}}"#
    ));
    assert!(!is_invalid_thinking_signature_400(
        StatusCode::BAD_REQUEST,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"cache_control exceeds four breakpoints"}}"#
    ));
    assert!(!is_invalid_thinking_signature_400(
        StatusCode::TOO_MANY_REQUESTS,
        "Invalid signature in thinking block"
    ));
}

pub(super) fn client_cancel_drop_guard_persists_499_only_when_armed_and_dispatched() {
    #[derive(Default)]
    struct CancelTestSink {
        usage: Mutex<Vec<UsageLogRow>>,
    }
    #[async_trait::async_trait]
    impl LogSink for CancelTestSink {
        fn enqueue_usage(&self, row: UsageLogRow) {
            self.usage.lock().unwrap().push(row);
        }
        fn enqueue_attempt(&self, _row: RequestAttemptRow) {}
        fn enqueue_debug(&self, _row: gateway_store::RequestDebugRow) {}
        fn mark_inflight(&self, _req_id: &str, _meta: &InflightMeta) {}
        fn clear_inflight(&self, _req_id: &str) {}
        async fn drain(
            &self,
            _timeout: Duration,
        ) -> Result<gateway_store::DrainStats, gateway_store::StoreError> {
            Ok(gateway_store::DrainStats::default())
        }
    }

    let engine = Arc::new(SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    let log_sink = Arc::new(CancelTestSink::default());
    let log_sink_dyn: Arc<dyn LogSink> = log_sink.clone();
    let ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req_cancel_drop_1"),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(b"{}"),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("key_1"),
            ..ApiKeyAuthRecord::default()
        },
        client_ip: None,
        device_id: None,
    };

    {
        let mut g = ClientCancelDropGuard::new(
            Arc::clone(&engine),
            Arc::clone(&log_sink_dyn),
            None,
            &ctx,
            Instant::now(),
        );
        g.state_mut().dispatched = true;
        g.state_mut().requested_model = "gpt-5.4".to_owned();
        g.state_mut().logged_vm_id = Some("vm-c-01".to_owned());
        g.state_mut().account_id = Some("acct-1".to_owned());
        g.disarm();
    }
    assert!(log_sink.usage.lock().unwrap().is_empty());

    {
        let mut g = ClientCancelDropGuard::new(
            Arc::clone(&engine),
            Arc::clone(&log_sink_dyn),
            None,
            &ctx,
            Instant::now(),
        );
        g.state_mut().dispatched = true;
        g.state_mut().requested_model = "gpt-5.4".to_owned();
        g.state_mut().upstream_model = Some("gpt-5.4".to_owned());
        g.state_mut().stream = true;
        g.state_mut().logged_vm_id = Some("vm-c-01".to_owned());
        g.state_mut().account_id = Some("acct-1".to_owned());
        g.state_mut().logged_usage_account_id = Some("acct-1".to_owned());
        g.state_mut().via_str = Some("codex_oauth");
        g.state_mut().attempt_count = 1;
    }
    let rows = log_sink.usage.lock().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].request_id, "req_cancel_drop_1");
    assert_eq!(rows[0].status, Some(499));
    assert_eq!(rows[0].final_state.as_deref(), Some("cancelled"));
    assert_eq!(rows[0].error_code.as_deref(), Some("client_cancelled"));
    assert_eq!(rows[0].vm_id.as_deref(), Some("vm-c-01"));
}

pub(super) async fn stage3_unified_crag_caller_cwd_and_delegated_count_tokens() {
    use http_body_util::BodyExt;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, ManualClock};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    struct Stage3License;
    impl gateway_risk::CragLicenseVerifier for Stage3License {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    struct TempFileDrop(std::path::PathBuf);
    impl Drop for TempFileDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[derive(Default)]
    struct Stage3VmFleet {
        vms: std::sync::Mutex<Vec<gateway_store::VmRuntimeRecord>>,
    }
    impl FleetSnapshotStore for Stage3VmFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: json!({ "compatibility": { "count_tokens": true, "home_path_unify": false } }),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.vm_id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .map(Arc::new)
                .collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("uds-s3-tok"))
        }
    }

    let uds_path = std::env::temp_dir().join(format!("crag-stage3-{}.sock", uuid::Uuid::new_v4()));
    let _ = std::fs::remove_file(&uds_path);
    let _uds_guard = TempFileDrop(uds_path.clone());
    let uds_listener = tokio::net::UnixListener::bind(&uds_path).unwrap();
    let captured_uds: Arc<std::sync::Mutex<Vec<(String, Bytes)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_uds_srv = Arc::clone(&captured_uds);

    let sse_win_restore = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s3\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"container\":{\"id\":\"cntr_s3_01\",\"expires_at\":\"2026-12-31T00:00:00Z\"},\"stop_details\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Checked /home/kvmdev/work/win-repo/src/lib.rs, memory /home/kvmdev/.claude/projects/-home-kvmdev-work-win-repo/memory/MEMORY.md, legacy workRoot /home/kvmdev/.claude/projects/-home-kvmdev-work/memory/MEMORY.md and /home/kvmdev/.claude/projects/-home-kvmdev/memory/MEMORY.md\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01s3\",\"name\":\"Read\",\"input\":{},\"caller\":{\"type\":\"direct\"}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"/home/kvmdev/work/win-\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"repo/src/lib.rs\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null,\"stop_details\":{\"type\":\"end_turn\",\"category\":\"normal\"}},\"context_management\":{\"applied_edits\":[{\"type\":\"clear_tool_uses_20250919\"}]},\"usage\":{\"output_tokens\":12}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let uds_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = uds_listener.accept().await {
            let cap = Arc::clone(&captured_uds_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let path = req.uri().path().to_owned();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        cap.lock().unwrap().push((path.clone(), body));
                        let resp = if path.contains("count_tokens") {
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    br#"{"input_tokens":42}"#,
                                )))
                                .unwrap()
                        } else {
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    sse_win_restore.as_bytes(),
                                )))
                                .unwrap()
                        };
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let clock = Arc::new(ManualClock::new(30_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-stage3"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("claude_vm:vm-s3"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-s3"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 1,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 8,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: None,
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("claude_vm:vm-s3"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-s3"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let mut vm = gateway_store::VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-s3"),
        node_key: CompactString::const_new("claude_vm:vm-s3"),
        account_id: Some(CompactString::const_new(
            "11111111-1111-4111-8111-333333333333",
        )),
        dataplane: CompactString::const_new("crag"),
        is_kvm: true,
        virtual_cwd: None,
        slot_os_family: Some(CompactString::const_new("linux")),
        slot_work_root: Some("/home/kvmdev/work".to_owned()),
        slot_timezone: Some("Asia/Tokyo".into()),
        slot_locale: Some("ja-JP".into()),
        persona_preset: Some("official_full".to_owned()),
        kernel_socket: Some(uds_path.clone()),
        worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
        kernel_capabilities: vec![
            CompactString::const_new("headless_claude_bridge_v1"),
            CompactString::const_new("prompt_spec_v1"),
            CompactString::const_new("caller_cwd_env_passthrough_v1"),
        ],
        ..Default::default()
    };
    let fleet = Arc::new(Stage3VmFleet {
        vms: std::sync::Mutex::new(vec![vm.clone()]),
    });
    let crag_client = Arc::new(crate::crag_uds::CragUdsClient::new(
        std::path::PathBuf::from("/virtual"),
        fleet.clone(),
        Arc::new(Stage3License),
    ));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::clone(&crag_client),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-stage3"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };

    let mut leak_hdrs = HeaderMap::new();
    leak_hdrs.insert(
        "x-claude-code-auxiliary-type",
        "cowork_memory_save".parse().unwrap(),
    );
    leak_hdrs.insert("x-claude-code-agent-id", "ag-leak".parse().unwrap());
    leak_hdrs.insert(
        "x-claude-code-prompt-id",
        "11111111-2222-4333-8444-555555555555".parse().unwrap(),
    );
    let win_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 64000,
            "system": [
                { "type": "text", "text": "# Environment\n - Primary working directory: C:\\Users\\bob\\win-repo\n - Platform: win32\n - Timezone: Europe/Berlin\n - Language: de-DE" },
                { "type": "text", "text": "# Memory\n\nYou have a persistent file-based memory at `C:\\Users\\bob\\.claude\\projects\\C--Users-bob-win-repo\\memory\\`." }
            ],
            "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
            "messages": [{ "role": "user", "content": r"Read C:\Users\bob\win-repo\src\lib.rs" }]
        }))
        .unwrap(),
    );
    let out_win = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-s3-win"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: leak_hdrs.clone(),
            raw_body: win_body,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_win) = out_win else {
        panic!("expected Immediate JSON response for stream=false");
    };
    assert_eq!(resp_win.status, StatusCode::OK);
    let resp_json: Value = serde_json::from_slice(&resp_win.body).unwrap();
    assert_eq!(
        resp_json["content"][0]["text"],
        r"Checked C:\Users\bob\win-repo\src\lib.rs, memory C:\Users\bob\.claude\projects\C--Users-bob-win-repo\memory\MEMORY.md, legacy workRoot C:\Users\bob\.claude\projects\C--Users-bob-win-repo\memory\MEMORY.md and C:\Users\bob\.claude\projects\C--Users-bob-win-repo\memory\MEMORY.md"
    );
    assert_eq!(
        resp_json["content"][1]["input"]["file_path"],
        r"C:\Users\bob\win-repo\src\lib.rs"
    );
    assert_eq!(
        resp_json["content"][1]["caller"],
        json!({ "type": "direct" })
    );
    assert_eq!(
        resp_json["container"],
        json!({ "id": "cntr_s3_01", "expires_at": "2026-12-31T00:00:00Z" })
    );
    assert_eq!(
        resp_json["stop_details"],
        json!({ "type": "end_turn", "category": "normal" })
    );
    assert_eq!(
        resp_json["context_management"],
        json!({ "applied_edits": [{ "type": "clear_tool_uses_20250919" }] })
    );

    let win_stream_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": true,
            "max_tokens": 64000,
            "system": [
                { "type": "text", "text": "# Environment\n - Primary working directory: C:\\Users\\bob\\win-repo\n - Platform: win32" },
                { "type": "text", "text": "# Memory\n\nYou have a persistent file-based memory at `C:\\Users\\bob\\.claude\\projects\\C--Users-bob-win-repo\\memory\\`." }
            ],
            "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
            "messages": [{ "role": "user", "content": r"Read C:\Users\bob\win-repo\src\lib.rs" }]
        }))
        .unwrap(),
    );
    let out_win_sse = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-s3-win-sse"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: win_stream_body,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut resp_win_sse) = out_win_sse else {
        panic!("expected Stream response for stream=true");
    };
    assert_eq!(resp_win_sse.status, StatusCode::OK);
    let mut sse_raw_bytes = Vec::new();
    while let Some(chunk) = resp_win_sse.body_rx.recv().await {
        sse_raw_bytes.extend_from_slice(&chunk);
    }
    let sse_text = String::from_utf8(sse_raw_bytes).unwrap();
    for required_ev in [
        "event: message_start",
        "event: content_block_start",
        "event: content_block_delta",
        "event: content_block_stop",
        "event: message_delta",
        "event: message_stop",
    ] {
        assert!(
            sse_text.contains(required_ev),
            "missing {required_ev} in {sse_text}"
        );
    }
    assert!(
        sse_text.contains("\"caller\":{\"type\":\"direct\"}"),
        "dropped tool_use.caller: {sse_text}"
    );
    assert!(
        sse_text.contains(
            "\"container\":{\"expires_at\":\"2026-12-31T00:00:00Z\",\"id\":\"cntr_s3_01\"}"
        ) || sse_text.contains("\"cntr_s3_01\""),
        "dropped container: {sse_text}"
    );
    assert!(
        sse_text.contains("\"stop_details\":{"),
        "dropped stop_details: {sse_text}"
    );
    assert!(
        sse_text.contains("\"context_management\":{"),
        "dropped context_management: {sse_text}"
    );
    assert!(
        !sse_text.contains("/home/kvmdev/"),
        "slot path leaked in SSE: {sse_text}"
    );
    let mut streamed_tool_json = String::new();
    for line in sse_text.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if v["delta"]["type"] == "input_json_delta" {
                    streamed_tool_json.push_str(v["delta"]["partial_json"].as_str().unwrap_or(""));
                }
            }
        }
    }
    let parsed_stream_tool: Value =
        serde_json::from_str(&streamed_tool_json).expect("streamed tool JSON must be valid");
    assert_eq!(
        parsed_stream_tool["file_path"],
        r"C:\Users\bob\win-repo\src\lib.rs"
    );
    {
        let log = captured_uds.lock().unwrap();
        let env: Value = serde_json::from_slice(&log[0].1).unwrap();
        let raw_env_str = String::from_utf8_lossy(&log[0].1);
        assert!(!raw_env_str.contains(r"C:\\Users\\bob"));
        assert!(!raw_env_str.contains("Europe/Berlin"));
        assert!(!raw_env_str.contains("de-DE"));
        let env_sec = &env["prompt_spec"]["sections"]["environment"];
        assert_eq!(env_sec["enabled"], true);
        assert_eq!(env_sec["timezone_value"], "Asia/Tokyo");
        assert_eq!(env_sec["locale_value"], "ja-JP");
        assert_eq!(env_sec["cwd"], "/home/kvmdev/work/win-repo");
        assert!(env_sec.get("slot_defaults").is_none());
        assert_eq!(env["caller_cwd"], "/home/kvmdev/work/win-repo");
        assert_eq!(env["virtual_cwd"], "/home/kvmdev/work/win-repo");
        assert!(
            env["body"]["messages"]
                .to_string()
                .contains("/home/kvmdev/work/win-repo/src/lib.rs")
        );
        assert!(
            !env["body"]["messages"]
                .to_string()
                .contains("Platform: win32"),
            "cross-OS caller Platform must not leak into messages[0]"
        );
        assert!(env["headers"].get("x-claude-code-auxiliary-type").is_none());
        assert!(env["headers"].get("x-claude-code-agent-id").is_none());
        assert_ne!(
            env["headers"]["x-claude-code-prompt-id"],
            "11111111-2222-4333-8444-555555555555"
        );
    }

    let compact_msg = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-haiku-4-5",
            "stream": false,
            "max_tokens": 256,
            "system": [{ "type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations." }],
            "messages": [{ "role": "user", "content": "Summarize our chat." }]
        }))
        .unwrap(),
    );
    let out_compact = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-s3-compact"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: compact_msg,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        out_compact,
        UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK
    ));
    {
        let log = captured_uds.lock().unwrap();
        assert_eq!(log[2].0, "/internal/v1/messages");
        let env: Value = serde_json::from_slice(&log[2].1).unwrap();
        assert!(env["body"].get("system").is_none());
        assert_eq!(env["builtin_task_kind"], "compact");
        assert_eq!(env["compaction_trigger"], "true");
        assert_eq!(env["prompt_spec"]["builtin_task_kind"], "compact");
        let msg0 = serde_json::to_string(&env["body"]["messages"][0]).unwrap();
        assert!(!msg0.contains("tasked with summarizing conversations"));
    }

    vm.persona_preset = Some("zero".to_owned());
    fleet.vms.lock().unwrap()[0] = vm.clone();
    let zero_msg = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 256,
            "system": [
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." },
                { "type": "text", "text": "Explicit zero custom rule." }
            ],
            "messages": [{ "role": "user", "content": "hello zero" }]
        }))
        .unwrap(),
    );
    let out_zero = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-s3-zero"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: zero_msg,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        out_zero,
        UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK
    ));
    {
        let log = captured_uds.lock().unwrap();
        let env: Value = serde_json::from_slice(&log[3].1).unwrap();
        assert_eq!(env["prompt_spec"]["mode"], "zero");
        let sys = env["body"]["system"].as_array().unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["text"], "Explicit zero custom rule.");
    }

    let ct_local = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "messages": [{ "role": "user", "content": "count local" }]
        }))
        .unwrap(),
    );
    let uds_before_ct = captured_uds.lock().unwrap().len();
    let out_ct = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-s3-ct-local"),
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            headers: HeaderMap::new(),
            raw_body: ct_local,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_resp) = out_ct else {
        panic!("expected immediate local count_tokens response");
    };
    assert_eq!(ct_resp.status, StatusCode::OK);
    assert_eq!(captured_uds.lock().unwrap().len(), uds_before_ct);

    assert!(
        !vm_supports_count_tokens_prompt_spec(&engine, &vm),
        "legacy CRAG slot without crag_count_tokens_prompt_spec_v1 must return false"
    );
    let mut vm_upgraded = vm.clone();
    vm_upgraded
        .kernel_capabilities
        .push(CompactString::const_new(
            gateway_store::CAP_CRAG_COUNT_TOKENS_PROMPT_SPEC_V1,
        ));
    assert!(
        vm_supports_count_tokens_prompt_spec(&engine, &vm_upgraded),
        "CRAG slot advertising crag_count_tokens_prompt_spec_v1 must return true"
    );
    let mut vm_non_crag = vm_upgraded.clone();
    vm_non_crag.dataplane = CompactString::const_new("shm");
    assert!(
        !vm_supports_count_tokens_prompt_spec(&engine, &vm_non_crag),
        "non-CRAG dataplane must never advertise CRAG count_tokens prompt_spec delegation"
    );
    if let Some(rt) = engine.config_snapshot().get_node_rt(vm.node_key.as_str()) {
        rt.inner.lock().runtime_capabilities.insert(
            gateway_store::CAP_CRAG_COUNT_TOKENS_PROMPT_SPEC_V1.to_owned(),
            true,
        );
    }
    assert!(
        vm_supports_count_tokens_prompt_spec(&engine, &vm),
        "live runtime_capabilities must enable crag_count_tokens_prompt_spec_v1"
    );

    assert!(
        !vm_supports_request_cache_ttl_none(&engine, &vm),
        "CRAG slot without request_cache_ttl_none must never receive cache_ttl none"
    );
    let mut vm_none = vm.clone();
    vm_none.kernel_capabilities.push(CompactString::const_new(
        gateway_store::CAP_REQUEST_CACHE_TTL_NONE,
    ));
    assert!(!vm_supports_request_cache_ttl_none(&engine, &vm_none));
    engine
        .config_snapshot()
        .get_node_rt(vm.node_key.as_str())
        .unwrap()
        .inner
        .lock()
        .runtime_capabilities
        .clear();
    assert!(vm_supports_request_cache_ttl_none(&engine, &vm_none));
    let mut vm_none_shm = vm_none.clone();
    vm_none_shm.dataplane = CompactString::const_new("shm");
    assert!(!vm_supports_request_cache_ttl_none(&engine, &vm_none_shm));
    if let Some(rt) = engine.config_snapshot().get_node_rt(vm.node_key.as_str()) {
        rt.inner
            .lock()
            .runtime_capabilities
            .insert(gateway_store::CAP_REQUEST_CACHE_TTL_NONE.to_owned(), true);
    }
    assert!(
        vm_supports_request_cache_ttl_none(&engine, &vm),
        "live runtime_capabilities must enable request_cache_ttl_none"
    );

    let mut vm_linux = vm.clone();
    vm_linux.persona_preset = Some("official_full".to_owned());
    vm_linux.kernel_capabilities = vec![
        CompactString::const_new("headless_claude_bridge_v1"),
        CompactString::const_new("prompt_spec_v1"),
    ];
    fleet.vms.lock().unwrap()[0] = vm_linux.clone();
    assert!(!vm_accepts_caller_cwd(&engine, &vm_linux));
    engine.update_telemetry_from(
        scheduler_proto::TelemetrySource::ControlPlane,
        scheduler_proto::TelemetryBatchRequest {
            source: scheduler_proto::TelemetrySource::ControlPlane,
            nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm-s3"),
                runtime_capabilities: Some(
                    [
                        ("os_custom_erofs".to_owned(), true),
                        ("request_model".to_owned(), false),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            }],
        },
    );
    engine.update_telemetry_from(
        scheduler_proto::TelemetrySource::ControlPlane,
        scheduler_proto::TelemetryBatchRequest {
            source: scheduler_proto::TelemetrySource::ControlPlane,
            nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm-s3"),
                runtime_capabilities_add: Some(
                    [
                        ("caller_cwd_env_passthrough_v1".to_owned(), true),
                        ("request_model".to_owned(), true),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            }],
        },
    );
    assert!(vm_accepts_caller_cwd(&engine, &vm_linux));
    {
        let snap = engine.config_snapshot();
        let rt = snap.get_node_rt("claude_vm:vm-s3").unwrap();
        let caps = &rt.inner.lock().runtime_capabilities;
        assert_eq!(caps.get("os_custom_erofs"), Some(&true));
        assert_eq!(caps.get("request_model"), Some(&false));
        assert_eq!(caps.get("caller_cwd_env_passthrough_v1"), Some(&true));
    }
    for (label, stream) in [("linux-json", false), ("linux-sse", true)] {
        let linux_body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "stream": stream,
                "max_tokens": 64000,
                "system": [
                    { "type": "text", "text": "# Environment\n - Primary working directory: /home/alice/win-repo\n - Platform: linux" },
                    { "type": "text", "text": "# Memory\n\nYou have a persistent file-based memory at `/home/alice/.claude/projects/-home-alice-win-repo/memory/`." }
                ],
                "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
                "messages": [{ "role": "user", "content": "Read /home/alice/win-repo/src/lib.rs and /home/alice/.claude/projects/-home-alice-win-repo/memory/MEMORY.md" }]
            }))
            .unwrap(),
        );
        let before = captured_uds.lock().unwrap().len();
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-s3-{label}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: linux_body,
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let client_text = match out {
            UnifiedExecutionOutcome::Immediate(r) => {
                assert_eq!(r.status, StatusCode::OK, "{label}");
                String::from_utf8_lossy(&r.body).into_owned()
            }
            UnifiedExecutionOutcome::Stream(mut r) => {
                assert_eq!(r.status, StatusCode::OK, "{label}");
                let mut raw = Vec::new();
                while let Some(chunk) = r.body_rx.recv().await {
                    raw.extend_from_slice(&chunk);
                }
                String::from_utf8_lossy(&raw).into_owned()
            }
            UnifiedExecutionOutcome::FallbackToNode => panic!("{label}: unexpected fallback"),
        };
        assert!(
            client_text
                .contains("/home/alice/.claude/projects/-home-alice-win-repo/memory/MEMORY.md"),
            "{label}: {client_text}"
        );
        assert!(
            !client_text.contains("/home/kvmdev/.claude/projects/-home-kvmdev/memory"),
            "{label}: slot-home memory dir leaked: {client_text}"
        );
        assert!(
            !client_text.contains("/home/kvmdev/.claude/projects/-home-kvmdev-work/memory"),
            "{label}: slot workRoot memory dir leaked: {client_text}"
        );
        assert!(
            client_text.contains("\"caller\":{\"type\":\"direct\"}")
                || client_text.contains("\"direct\""),
            "{label}: tool_use.caller dropped: {client_text}"
        );
        assert!(
            client_text.contains("\"cntr_s3_01\""),
            "{label}: container dropped: {client_text}"
        );
        assert!(
            client_text.contains("\"stop_details\""),
            "{label}: stop_details dropped: {client_text}"
        );
        assert!(
            client_text.contains("\"context_management\""),
            "{label}: context_management dropped: {client_text}"
        );
        if stream {
            for ev in [
                "event: message_start",
                "event: content_block_start",
                "event: content_block_delta",
                "event: content_block_stop",
                "event: message_delta",
                "event: message_stop",
            ] {
                assert!(
                    client_text.contains(ev),
                    "{label}: missing {ev}: {client_text}"
                );
            }
        }
        let log = captured_uds.lock().unwrap();
        let env: Value = serde_json::from_slice(&log[before].1).unwrap();
        assert_eq!(env["caller_cwd"], "/home/alice/win-repo", "{label}");
        assert!(env.get("virtual_cwd").is_none(), "{label}");
        assert_eq!(
            env["prompt_spec"]["sections"]["environment"]["cwd"], "/home/alice/win-repo",
            "{label}"
        );
        assert!(
            env["body"]["messages"]
                .to_string()
                .contains("/home/alice/win-repo/src/lib.rs"),
            "{label}"
        );
        assert!(
            env["body"]["messages"]
                .to_string()
                .contains("/home/alice/.claude/projects/-home-alice-win-repo/memory/MEMORY.md"),
            "{label}: {}",
            env["body"]["messages"]
        );
    }
    fleet.vms.lock().unwrap()[0] = vm.clone();

    uds_handle.abort();
}

pub(super) async fn stage3_crag_guest_home_fingerprint_username_and_win32_sse_memory_reverse_map() {
    use http_body_util::BodyExt;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::EngineOptions;
    use scheduler_proto::{BootstrapRequest, Role};

    struct R3License;
    impl gateway_risk::CragLicenseVerifier for R3License {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }
    struct TempSock(std::path::PathBuf);
    impl Drop for TempSock {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    struct R3Fleet(std::sync::Mutex<Vec<gateway_store::VmRuntimeRecord>>);
    impl FleetSnapshotStore for R3Fleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: json!({ "compatibility": { "home_path_unify": false } }),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.vm_id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .map(Arc::new)
                .collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("uds-r3-tok"))
        }
    }

    let uds_path = std::env::temp_dir().join(format!("crag-r3-{}.sock", uuid::Uuid::new_v4()));
    let _ = std::fs::remove_file(&uds_path);
    let _guard = TempSock(uds_path.clone());
    let listener = tokio::net::UnixListener::bind(&uds_path).unwrap();

    let sse_guest_home = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_r3_gh\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Legacy /home/guestbob/.claude/projects/-home-guestbob/memory/MEMORY.md and srv /home/guestbob/.claude/projects/-srv-app/memory/MEMORY.md\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01r3gh\",\"name\":\"Read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"/home/guestbob/.claude/projects/-srv-\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"app/memory/user.md\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":10}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let sse_win32_mem = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_r3_w32\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01r3w32\",\"name\":\"Read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"C:\\\\\\\\Users\\\\\\\\slotwin\\\\\\\\.claude\\\\\\\\projects\\\\\\\\C--Users-slotwin-work-\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"repo\\\\\\\\memory\\\\\\\\MEMORY.md\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":10}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let mode_win = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mode_win_srv = Arc::clone(&mode_win);
    let srv_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mode = Arc::clone(&mode_win_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let mode = Arc::clone(&mode);
                    async move {
                        let _ = req.into_body().collect().await;
                        let body = if mode.load(std::sync::atomic::Ordering::SeqCst) {
                            sse_win32_mem
                        } else {
                            sse_guest_home
                        };
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    body.as_bytes(),
                                )))
                                .unwrap(),
                        )
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let raw_vm = json!({
        "id": "vm-r3",
        "status": "running",
        "dataplane": "crag",
        "runtime": {
            "type": "kvm",
            "kernel_socket": uds_path.to_string_lossy(),
            "worker_token_file": "/virtual/tok"
        },
        "claude": { "account_uuid": "11111111-1111-4111-8111-555555555555" },
        "persona_preset": "official_full",
        "fingerprint": { "username": "guestbob" },
        "machine_profile": {
            "os_family": "linux",
            "username": "profilealice",
            "work_root": "/home/profilealice/work"
        },
        "capabilities": [
            "headless_claude_bridge_v1",
            "prompt_spec_v1",
            "caller_cwd_env_passthrough_v1"
        ]
    });
    let vm_guest = gateway_store::parse_vm_runtime_record(
        std::path::Path::new("/virtual"),
        &raw_vm,
        &json!({}),
    )
    .expect("parse real vm record");

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-r3"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: serde_json::from_value(json!({
            "config_version": 1,
            "nodes": [{
                "node_key": "claude_vm:vm-r3",
                "node_type": "claude_vm",
                "node_id": "vm-r3",
                "provider": "anthropic",
                "protocol": "anthropic",
                "capacity": { "max_concurrency": 8 }
            }],
            "pools": [{
                "id": "__virtual_claude__",
                "members": [{
                    "node_key": "claude_vm:vm-r3",
                    "node_type": "claude_vm",
                    "node_id": "vm-r3",
                    "enabled": true,
                    "member_role": "active",
                    "member_order": 1
                }]
            }]
        }))
        .unwrap(),
        ..Default::default()
    });

    let fleet = Arc::new(R3Fleet(std::sync::Mutex::new(vec![vm_guest])));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(R3License),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-r3"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };

    for (label, stream) in [("guest-json", false), ("guest-sse", true)] {
        let body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "stream": stream,
                "max_tokens": 64000,
                "system": [
                    { "type": "text", "text": "# Environment\n - Primary working directory: /srv/app\n - Platform: linux" },
                    { "type": "text", "text": "# Memory\n\nYou have a persistent file-based memory at `/root/.claude/projects/-srv-app/memory/`." }
                ],
                "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
                "messages": [{ "role": "user", "content": "Read /srv/app/main.rs" }]
            }))
            .unwrap(),
        );
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-r3-{label}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: body,
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        match out {
            UnifiedExecutionOutcome::Immediate(r) => {
                assert_eq!(r.status, StatusCode::OK, "{label}");
                let v: Value = serde_json::from_slice(&r.body).unwrap();
                assert_eq!(
                    v["content"][0]["text"],
                    "Legacy /root/.claude/projects/-srv-app/memory/MEMORY.md and srv /root/.claude/projects/-srv-app/memory/MEMORY.md"
                );
                assert_eq!(
                    v["content"][1]["input"]["file_path"],
                    "/root/.claude/projects/-srv-app/memory/user.md"
                );
            }
            UnifiedExecutionOutcome::Stream(mut r) => {
                assert_eq!(r.status, StatusCode::OK, "{label}");
                let mut raw = Vec::new();
                while let Some(c) = r.body_rx.recv().await {
                    raw.extend_from_slice(&c);
                }
                let txt = String::from_utf8(raw).unwrap();
                assert!(!txt.contains("/home/guestbob"), "{label} leaked: {txt}");
                let mut tool_json = String::new();
                for line in txt.lines() {
                    if let Some(d) = line.strip_prefix("data: ") {
                        if let Ok(v) = serde_json::from_str::<Value>(d) {
                            if v["delta"]["type"] == "input_json_delta" {
                                tool_json
                                    .push_str(v["delta"]["partial_json"].as_str().unwrap_or(""));
                            }
                        }
                    }
                }
                let parsed: Value = serde_json::from_str(&tool_json).unwrap();
                assert_eq!(
                    parsed["file_path"],
                    "/root/.claude/projects/-srv-app/memory/user.md"
                );
            }
            UnifiedExecutionOutcome::FallbackToNode => panic!("unexpected fallback"),
        }
    }

    let raw_win_vm = json!({
        "id": "vm-r3",
        "status": "running",
        "dataplane": "crag",
        "runtime": {
            "type": "docker",
            "kernel_socket": uds_path.to_string_lossy(),
            "worker_token_file": "/virtual/tok"
        },
        "claude": { "account_uuid": "11111111-1111-4111-8111-555555555555" },
        "persona_preset": "official_full",
        "computer_os": "windows",
        "machine_profile": {
            "os_family": "win32",
            "username": "slotwin",
            "work_root": "C:\\Users\\slotwin\\work"
        },
        "capabilities": [
            "headless_claude_bridge_v1",
            "prompt_spec_v1",
            "caller_cwd_env_passthrough_v1"
        ]
    });
    let vm_win = gateway_store::parse_vm_runtime_record(
        std::path::Path::new("/virtual"),
        &raw_win_vm,
        &json!({}),
    )
    .expect("parse win32 vm record");
    assert_eq!(vm_win.slot_os_family.as_deref(), Some("win32"));
    assert_eq!(
        vm_win.slot_work_root.as_deref(),
        Some(r"C:\Users\slotwin\work")
    );
    fleet.0.lock().unwrap()[0] = vm_win;
    mode_win.store(true, std::sync::atomic::Ordering::SeqCst);

    let win_req_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": true,
            "max_tokens": 64000,
            "system": [
                { "type": "text", "text": "# Environment\n - Primary working directory: /home/alice/repo\n - Platform: linux" },
                { "type": "text", "text": "# Memory\n\nYou have a persistent file-based memory at `/home/alice/.claude/projects/-home-alice-repo/memory/`." }
            ],
            "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
            "messages": [{ "role": "user", "content": "Read /home/alice/repo/src/lib.rs" }]
        }))
        .unwrap(),
    );
    let out_w32 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-r3-win32-sse"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: win_req_body,
            api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut resp_w32) = out_w32 else {
        panic!("expected Stream response");
    };
    assert_eq!(resp_w32.status, StatusCode::OK);
    let mut raw_w32 = Vec::new();
    while let Some(c) = resp_w32.body_rx.recv().await {
        raw_w32.extend_from_slice(&c);
    }
    let txt_w32 = String::from_utf8(raw_w32).unwrap();
    assert!(
        !txt_w32.contains("slotwin"),
        "Win32 memory leaked: {txt_w32}"
    );
    let mut w32_tool_json = String::new();
    for line in txt_w32.lines() {
        if let Some(d) = line.strip_prefix("data: ") {
            if let Ok(v) = serde_json::from_str::<Value>(d) {
                if v["delta"]["type"] == "input_json_delta" {
                    w32_tool_json.push_str(v["delta"]["partial_json"].as_str().unwrap_or(""));
                }
            }
        }
    }
    let parsed_w32: Value =
        serde_json::from_str(&w32_tool_json).expect("streamed Win32 memory tool JSON must parse");
    assert_eq!(
        parsed_w32["file_path"],
        "/home/alice/.claude/projects/-home-alice-repo/memory/MEMORY.md"
    );

    srv_handle.abort();
}

pub(super) struct CaptureBillingAuthStore {
    deltas: std::sync::Mutex<Vec<BillingDelta>>,
    pause_flush: std::sync::atomic::AtomicBool,
    flushing: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    flushed: tokio::sync::Notify,
}

impl CaptureBillingAuthStore {
    pub(super) fn new() -> Self {
        Self {
            deltas: std::sync::Mutex::new(Vec::new()),
            pause_flush: Default::default(),
            flushing: Default::default(),
            resume: Default::default(),
            flushed: Default::default(),
        }
    }

    pub(super) fn take_deltas(&self) -> Vec<BillingDelta> {
        std::mem::take(&mut *self.deltas.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl gateway_store::AuthStore for CaptureBillingAuthStore {
    async fn authenticate_api_key(
        &self,
        _raw_key: &str,
    ) -> Result<Option<gateway_store::ApiKeyAuthRecord>, gateway_store::StoreError> {
        Ok(None)
    }

    async fn acquire_concurrency(
        &self,
        _key_id: &str,
        _max: u32,
    ) -> Result<gateway_store::ConcurrencyPermit, gateway_store::StoreError> {
        Ok(gateway_store::ConcurrencyPermit::new("test", "slot", None))
    }

    async fn record_billing_delta(
        &self,
        delta: BillingDelta,
    ) -> Result<(), gateway_store::StoreError> {
        self.deltas.lock().unwrap().push(delta);
        if self
            .pause_flush
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.flushing.notify_one();
            self.resume.notified().await;
            self.flushed.notify_one();
        }
        Ok(())
    }
}

struct CaptureObservabilitySink {
    deltas: std::sync::Mutex<Vec<gateway_store::CredentialLifecycleDelta>>,
}

impl CaptureObservabilitySink {
    fn new() -> Self {
        Self {
            deltas: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take_deltas(&self) -> Vec<gateway_store::CredentialLifecycleDelta> {
        std::mem::take(&mut *self.deltas.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl SidebandObservabilitySink for CaptureObservabilitySink {
    fn record_lifecycle_delta(&self, delta: gateway_store::CredentialLifecycleDelta) {
        self.deltas.lock().unwrap().push(delta);
    }

    fn record_evidence_capture(&self, _input: gateway_store::EvidenceCaptureInput) {}

    async fn flush(&self) -> Result<usize, gateway_store::StoreError> {
        Ok(0)
    }
}

pub(super) async fn client_cancelled_499_retains_observed_usage_applies_persona_hide_and_bills() {
    let log_sink = Arc::new(CaptureLogSink::new());
    let log_sink_dyn: Arc<dyn gateway_store::LogSink> = log_sink.clone();
    let auth_store = Arc::new(CaptureBillingAuthStore::new());
    let auth_store_dyn: Arc<dyn gateway_store::AuthStore> = auth_store.clone();
    let obs = Arc::new(CaptureObservabilitySink::new());
    let obs_dyn: Arc<dyn SidebandObservabilitySink> = obs.clone();
    let price_catalog = Arc::new(crate::pricing::PriceCatalog::new());

    let ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-499-observed"),
        api_key: gateway_store::ApiKeyAuthRecord {
            id: CompactString::const_new("key-499-1"),
            owner_id: Some(CompactString::const_new("user-499")),
            rate_multiplier: 1.5,
            ..Default::default()
        },
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(b"{}"),
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: None,
    };

    let observed = FlatUsage {
        input_tokens: Some(1_050),
        output_tokens: Some(200),
        cache_read_input_tokens: Some(500),
        cache_creation_input_tokens: Some(300),
        cache_creation_5m_tokens: Some(100),
        cache_creation_1h_tokens: Some(200),
        ..Default::default()
    };
    let hide_cfg = PersonaHideConfig {
        input_hide: 50,
        cache_hide: 100,
        min_input_tokens: 1,
        cache_ttl: "1h".to_owned(),
        ..Default::default()
    };
    let pending = enqueue_client_cancelled_usage_log(
        None,
        &log_sink_dyn,
        Some(&obs_dyn),
        &ctx,
        "claude-sonnet-4-6",
        Some("claude-sonnet-4-6"),
        true,
        ResolvedRequestLog::default(),
        Instant::now(),
        Some("vm-cancel-1"),
        Some("acct-cancel-1"),
        Some("claude:acct-cancel-1"),
        Some("crag-uds"),
        1,
        None,
        Some(120),
        Some(250),
        None,
        None,
        None,
        None,
        None,
        false,
        Some(CancelledUsageBilling {
            auth_store: &auth_store_dyn,
            price_catalog: &price_catalog,
            inbound_json: None,
            target_channel: TargetChannel::CcNativeCrag,
            observed_usage: Some(&observed),
            extra_billing: None,
            persona_hide: Some(&hide_cfg),
            cache_ttl: Some(ProtoCacheTtl::OneHour),
            fast_mode: false,
            service_tier: Some("standard"),
            upstream_service_tier: Some("standard"),
            service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
            outbound_service_tier: None,
            service_tier_trace: None,
        }),
    );
    let (delta, staged) = pending.expect("499 with observed usage must emit billing delta");
    auth_store_dyn
        .record_billing_delta_with_stage(delta, staged)
        .await
        .unwrap();

    let rows = log_sink.take_usage_rows();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.status, Some(499));
    assert_eq!(row.final_state.as_deref(), Some("cancelled"));
    assert_eq!(row.error_code.as_deref(), Some("client_cancelled"));
    assert_eq!(row.input_tokens, 1_000);
    assert_eq!(row.output_tokens, 200);
    assert_eq!(row.cache_read_tokens, 400);
    assert_eq!(row.cache_creation_tokens, Some(300));
    assert_eq!(row.cache_creation_5m_tokens, 100);
    assert_eq!(row.cache_creation_1h_tokens, 200);
    assert!(row.total_cost.unwrap_or(0.0) > 0.0);
    assert!(row.actual_cost.unwrap_or(0.0) > row.total_cost.unwrap_or(0.0));
    assert_eq!(row.upstream_service_tier.as_deref(), Some("standard"));

    let billed = auth_store.take_deltas();
    assert_eq!(billed.len(), 1);
    assert_eq!(billed[0].tokens_in, 1_000);
    assert_eq!(billed[0].tokens_out, 200);
    assert_eq!(billed[0].cache_read, 400);
    assert_eq!(billed[0].cache_write, 300);
    assert!((billed[0].cost_usd - row.actual_cost.unwrap()).abs() < 1e-12);

    let lc_deltas = obs.take_deltas();
    assert_eq!(lc_deltas.len(), 1);
    assert_eq!(lc_deltas[0].slot_id, "vm-cancel-1");
    assert_eq!(lc_deltas[0].http_status, 499);
    assert!(!lc_deltas[0].is_success);
    assert_eq!(lc_deltas[0].input_tokens, 1_000);
    assert!((lc_deltas[0].total_cost - row.total_cost.unwrap()).abs() < 1e-12);

    let mut unsplit_ctx = ctx.clone();
    unsplit_ctx.request_id = CompactString::const_new("req-499-unsplit");
    let unsplit = FlatUsage {
        cache_creation_input_tokens: Some(1_000),
        ..Default::default()
    };
    let (unsplit_delta, unsplit_staged) = enqueue_client_cancelled_usage_log(
        None,
        &log_sink_dyn,
        None,
        &unsplit_ctx,
        "claude-sonnet-4-6",
        Some("claude-sonnet-4-6"),
        true,
        ResolvedRequestLog::default(),
        Instant::now(),
        Some("vm-cancel-unsplit"),
        Some("acct-cancel-unsplit"),
        Some("claude:acct-cancel-unsplit"),
        Some("api-direct"),
        1,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        Some(CancelledUsageBilling {
            auth_store: &auth_store_dyn,
            price_catalog: &price_catalog,
            inbound_json: None,
            target_channel: TargetChannel::ApiDirect(WireProtocol::Anthropic),
            observed_usage: Some(&unsplit),
            extra_billing: None,
            persona_hide: None,
            cache_ttl: Some(ProtoCacheTtl::OneHour),
            fast_mode: false,
            service_tier: None,
            upstream_service_tier: None,
            service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
            outbound_service_tier: None,
            service_tier_trace: None,
        }),
    )
    .expect("unsplit cancellation with observed usage must emit billing delta");
    auth_store_dyn
        .record_billing_delta_with_stage(unsplit_delta, unsplit_staged)
        .await
        .unwrap();
    let unsplit_rows = log_sink.take_usage_rows();
    assert_eq!(unsplit_rows.len(), 1);
    assert_eq!(unsplit_rows[0].cache_creation_tokens, Some(1_000));
    assert_eq!(unsplit_rows[0].cache_creation_5m_tokens, 0);
    assert_eq!(unsplit_rows[0].cache_creation_1h_tokens, 1_000);
    assert!((unsplit_rows[0].cache_creation_cost.unwrap() - 0.006).abs() < 1e-12);
    let unsplit_billed = auth_store.take_deltas();
    assert_eq!(unsplit_billed.len(), 1);
    assert!((unsplit_billed[0].cost_usd - 0.009).abs() < 1e-12);

    let observed_google = FlatUsage {
        input_tokens: Some(12),
        cache_read_input_tokens: Some(30),
        output_tokens: Some(4),
        ..Default::default()
    };
    let google_hide = PersonaHideConfig {
        cache_hide: 5,
        ..Default::default()
    };
    let (delta, _) = enqueue_client_cancelled_usage_log(
        None,
        &log_sink_dyn,
        None,
        &ctx,
        "gemini-2.5-pro",
        Some("gemini-2.5-pro"),
        true,
        ResolvedRequestLog::default(),
        Instant::now(),
        Some("gemini-slot"),
        Some("gemini-account"),
        None,
        None,
        1,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        Some(CancelledUsageBilling {
            auth_store: &auth_store_dyn,
            price_catalog: &price_catalog,
            inbound_json: None,
            target_channel: TargetChannel::GeminiCrag,
            observed_usage: Some(&observed_google),
            extra_billing: None,
            persona_hide: Some(&google_hide),
            cache_ttl: None,
            fast_mode: false,
            service_tier: None,
            upstream_service_tier: None,
            service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
            outbound_service_tier: None,
            service_tier_trace: None,
        }),
    )
    .expect("Google cancellation with observed usage bills once");
    let google_rows = log_sink.take_usage_rows();
    assert_eq!(google_rows.len(), 1);
    let google = &google_rows[0];
    assert_eq!(
        (google.status, google.input_tokens, google.cache_read_tokens),
        (Some(499), 12, 25)
    );
    assert_eq!((delta.tokens_in, delta.cache_read), (12, 25));
    assert_eq!(observed_google.cache_read_input_tokens, Some(30));

    let empty_usage = FlatUsage::default();
    let pending_empty = enqueue_client_cancelled_usage_log(
        None,
        &log_sink_dyn,
        Some(&obs_dyn),
        &ctx,
        "claude-sonnet-4-6",
        Some("claude-sonnet-4-6"),
        true,
        ResolvedRequestLog::default(),
        Instant::now(),
        Some("vm-cancel-1"),
        Some("acct-cancel-1"),
        Some("claude:acct-cancel-1"),
        Some("crag-uds"),
        1,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        Some(CancelledUsageBilling {
            auth_store: &auth_store_dyn,
            price_catalog: &price_catalog,
            inbound_json: None,
            target_channel: TargetChannel::CcNativeCrag,
            observed_usage: Some(&empty_usage),
            extra_billing: None,
            persona_hide: Some(&hide_cfg),
            cache_ttl: None,
            fast_mode: false,
            service_tier: None,
            upstream_service_tier: None,
            service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
            outbound_service_tier: None,
            service_tier_trace: None,
        }),
    );
    assert!(
        pending_empty.is_none(),
        "499 with zero observed usage must not fabricate tokens or bill"
    );
    let rows_empty = log_sink.take_usage_rows();
    assert_eq!(rows_empty.len(), 1);
    assert_eq!(rows_empty[0].status, Some(499));
    assert_eq!(rows_empty[0].input_tokens, 0);
    assert_eq!(rows_empty[0].output_tokens, 0);
    assert_eq!(rows_empty[0].total_cost, None);
    assert_eq!(rows_empty[0].actual_cost, None);
    assert!(auth_store.take_deltas().is_empty());
}

pub(super) fn raw_attempt_telemetry_preserves_observed_usage_and_extra_billing_on_truncation() {
    let mut telemetry = RawAttemptTelemetry::default();
    let mut diagnostics = AttemptDiagnostics::default();
    let truncated_stream = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_t1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":4200,\"output_tokens\":2,\"cache_read_input_tokens\":18000,\"cache_creation_input_tokens\":1500,\"cache_creation\":{\"ephemeral_5m_input_tokens\":500,\"ephemeral_1h_input_tokens\":1000},\"service_tier\":\"standard\"}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":0,\"output_tokens\":310,\"server_tool_use\":{\"web_search_requests\":3},\"iterations\":[{\"type\":\"advisor_message\",\"model\":\"claude-opus-4-6\",\"input_tokens\":120,\"output_tokens\":30}]}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"text\":\"cut-mid-frame"
    );
    for chunk in truncated_stream.as_bytes().chunks(37) {
        telemetry.observe(chunk, &mut diagnostics);
    }
    telemetry.finish(&mut diagnostics);

    assert_eq!(telemetry.observed_usage.input_tokens, Some(4_200));
    assert_eq!(telemetry.observed_usage.output_tokens, Some(310));
    assert_eq!(
        telemetry.observed_usage.cache_read_input_tokens,
        Some(18_000)
    );
    assert_eq!(
        telemetry.observed_usage.cache_creation_input_tokens,
        Some(1_500)
    );
    assert_eq!(telemetry.observed_usage.cache_creation_5m_tokens, Some(500));
    assert_eq!(
        telemetry.observed_usage.cache_creation_1h_tokens,
        Some(1_000)
    );
    assert_eq!(telemetry.observed_service_tier.as_deref(), Some("standard"));
    assert_eq!(telemetry.observed_stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(telemetry.observed_extra_billing.web_search_requests, 3);
    assert_eq!(telemetry.observed_extra_billing.advisor_usage.len(), 1);

    let mut no_usage_tel = RawAttemptTelemetry::default();
    let mut no_usage_diag = AttemptDiagnostics::default();
    no_usage_tel.observe(
        b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"hello\"}}\n\n",
        &mut no_usage_diag,
    );
    no_usage_tel.finish(&mut no_usage_diag);
    assert_eq!(no_usage_tel.observed_usage, FlatUsage::default());
}

pub(super) async fn record_usage_and_billing_writes_image_columns_and_upstream_service_tier() {
    let log_sink = Arc::new(CaptureLogSink::new());
    let log_sink_dyn: Arc<dyn gateway_store::LogSink> = log_sink.clone();
    let billing = Arc::new(CaptureBillingAuthStore::new());
    let auth_store: Arc<dyn gateway_store::AuthStore> = billing.clone();
    let price_catalog = Arc::new(crate::pricing::PriceCatalog::new());

    let inbound = json!({
        "model": "gpt-5.4",
        "service_tier": "priority",
        "tools": [
            { "type": "image_generation", "model": "gpt-image-2.6-flare" }
        ]
    });
    let ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-img-tier-1"),
        api_key: gateway_store::ApiKeyAuthRecord {
            id: CompactString::const_new("key-img-1"),
            owner_id: Some(CompactString::const_new("user-img")),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from(serde_json::to_vec(&inbound).unwrap()),
        client_ip: None,
        device_id: None,
    };
    let mut extra = ExtraBillingUsage::default();
    extra.merge_from_json(&json!({
        "type": "response.completed",
        "response": {
            "service_tier": "priority",
            "tool_usage": {
                "image_gen": {
                    "input_tokens": 120,
                    "output_tokens": 4160,
                    "total_tokens": 4280,
                    "input_tokens_details": {
                        "text_tokens": 40, "image_tokens": 80
                    },
                    "cached_tokens":30, "cached_tokens_details": {
                        "cached_text_tokens":10,"cached_image_tokens":20
                    }
                }
            }
        }
    }));
    for terminal in ["response.completed", "response.failed"] {
        let mut partial = ExtraBillingUsage::default();
        let mut aggregate = json!({"input_tokens":100,"output_tokens":200,"input_tokens_details":{"text_tokens":50,"image_tokens":50}});
        for (cache, expected, incomplete) in [
            (None, 0.00665, true),
            (Some(0), 0.00665, false),
            (Some(20), 0.006, true),
        ] {
            if let Some(n) = cache {
                aggregate["cached_tokens"] = json!(n);
            }
            partial.merge_from_json(
                &json!({"type":terminal,"response":{"tool_usage":{"image_gen":aggregate}}}),
            );
            assert_eq!(
                partial
                    .image_usage_json
                    .as_deref()
                    .unwrap()
                    .contains("image_usage_incomplete"),
                incomplete
            );
            assert_eq!(
                price_catalog
                    .image_cost_from_usage(partial.image.as_ref().unwrap(), 0)
                    .image_cost,
                Some(expected),
                "{terminal}"
            );
        }
    }
    let usage = FlatUsage {
        input_tokens: Some(1_000),
        output_tokens: Some(250),
        ..Default::default()
    };
    record_usage_and_billing_standalone(
        None,
        &auth_store,
        &log_sink_dyn,
        &price_catalog,
        None,
        &ctx,
        Some(&inbound),
        "gpt-5.4",
        "gpt-5.4",
        "vm-codex-1",
        "acct-codex-1",
        TargetChannel::CodexOAuth,
        &usage,
        &extra,
        true,
        None,
        false,
        Some("priority"),
        800,
        None,
        UnifiedUsageLogMeta {
            upstream_service_tier: Some("priority".to_owned()),
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    let rows = log_sink.take_usage_rows();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.image_model.as_deref(), Some("gpt-image-2.6-flare"));
    assert_eq!(row.image_input_tokens, 120);
    assert_eq!(row.image_output_tokens, 4_160);
    assert!(row.image_usage.is_some());
    assert_eq!(row.image_cost, Some(0.1254825));
    let debits = billing.take_deltas();
    assert_eq!(debits.len(), 1);
    assert_eq!(row.actual_cost, Some(debits[0].cost_usd));
    assert_eq!(row.service_tier.as_deref(), Some("fast"));
    assert_eq!(row.upstream_service_tier.as_deref(), Some("priority"));
}

pub(super) fn raw_attempt_telemetry_extracts_usage_after_comment_or_id_prefix_lines() {
    let mut telemetry = RawAttemptTelemetry::default();
    let mut diagnostics = AttemptDiagnostics::default();
    let stream = concat!(
        ": keepalive\n",
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_prefixed\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":777,\"output_tokens\":1,\"cache_read_input_tokens\":222,\"cache_creation_input_tokens\":111}}}\n\n",
        "id: 42\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":88}}\n\n",
    );
    telemetry.observe(stream.as_bytes(), &mut diagnostics);
    telemetry.finish(&mut diagnostics);

    assert_eq!(telemetry.observed_usage.input_tokens, Some(777));
    assert_eq!(telemetry.observed_usage.output_tokens, Some(88));
    assert_eq!(telemetry.observed_usage.cache_read_input_tokens, Some(222));
    assert_eq!(
        telemetry.observed_usage.cache_creation_input_tokens,
        Some(111)
    );
    assert_eq!(telemetry.observed_stop_reason.as_deref(), Some("end_turn"));
}

pub(super) async fn client_cancel_drop_guard_bills_with_persona_hide_and_honors_reset_and_finalize()
{
    use scheduler_core::EngineOptions;

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let log_sink = Arc::new(CaptureLogSink::new());
    let log_sink_dyn: Arc<dyn gateway_store::LogSink> = log_sink.clone();
    let auth_store = Arc::new(CaptureBillingAuthStore::new());
    let auth_store_dyn: Arc<dyn gateway_store::AuthStore> = auth_store.clone();
    let price_catalog = Arc::new(crate::pricing::PriceCatalog::new());

    let ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-guard-hide-1"),
        api_key: gateway_store::ApiKeyAuthRecord {
            id: CompactString::const_new("key-guard-1"),
            owner_id: Some(CompactString::const_new("user-guard-1")),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(b"{}"),
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: None,
    };

    {
        let mut g = ClientCancelDropGuard::new(
            Arc::clone(&engine),
            Arc::clone(&log_sink_dyn),
            None,
            &ctx,
            Instant::now(),
        )
        .with_billing(
            Arc::clone(&auth_store_dyn),
            Arc::clone(&price_catalog),
            None,
        );
        let st = g.state_mut();
        st.dispatched = true;
        st.requested_model = "claude-sonnet-4-6".to_owned();
        st.upstream_model = Some("claude-sonnet-4-6".to_owned());
        st.via_str = Some("crag-uds");
        st.target_channel = Some(TargetChannel::CcNativeCrag);
        st.persona_hide = Some(PersonaHideConfig {
            input_hide: 50,
            cache_hide: 100,
            min_input_tokens: 1,
            cache_ttl: "1h".to_owned(),
            ..Default::default()
        });
        st.observe_usage(&FlatUsage {
            input_tokens: Some(1_050),
            output_tokens: Some(10),
            cache_read_input_tokens: Some(500),
            ..Default::default()
        });
    }
    let rows = log_sink.take_usage_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, Some(499));
    assert_eq!(rows[0].input_tokens, 1_000);
    assert_eq!(rows[0].output_tokens, 10);
    assert_eq!(rows[0].cache_read_tokens, 400);
    assert!(rows[0].total_cost.unwrap_or(0.0) > 0.0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let deltas = loop {
        let d = auth_store.take_deltas();
        if !d.is_empty() || tokio::time::Instant::now() >= deadline {
            break d;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].tokens_in, 1_000);
    assert_eq!(deltas[0].cache_read, 400);

    {
        let mut g = ClientCancelDropGuard::new(
            Arc::clone(&engine),
            Arc::clone(&log_sink_dyn),
            None,
            &ctx,
            Instant::now(),
        )
        .with_billing(
            Arc::clone(&auth_store_dyn),
            Arc::clone(&price_catalog),
            None,
        );
        let st = g.state_mut();
        st.dispatched = true;
        st.requested_model = "gpt-6.3-astra".into();
        st.upstream_model = Some(st.requested_model.clone());
        st.target_channel = Some(TargetChannel::CodexOAuth);
        let mut tel = RawAttemptTelemetry::default();
        let mut diag = AttemptDiagnostics::default();
        let event = json!({"type":"response.incomplete","response":{"usage":{"input_tokens":90,"output_tokens":12,"input_tokens_details":{"cached_tokens":60,"cache_write_tokens":20,"cache_write_tokens_details":{"ttl_30m_tokens":5,"ttl_12h_tokens":15}}}}});
        tel.observe(format!("data: {event}\n\n").as_bytes(), &mut diag);
        tel.finish(&mut diag);
        st.observe_usage(&tel.observed_usage);
        st.observe_usage(&tel.observed_usage);
    }
    let rows = log_sink.take_usage_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, Some(499));
    assert_eq!(rows[0].actual_cost, Some(0.000934));
    assert!(
        rows[0]
            .intercept
            .as_deref()
            .unwrap()
            .contains("ttl_12h_tokens")
    );
    let debits = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let d = auth_store.take_deltas();
            if !d.is_empty() {
                break d;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(debits.len(), 1);
    assert_eq!(Some(debits[0].cost_usd), rows[0].actual_cost);

    {
        let mut g = ClientCancelDropGuard::new(
            Arc::clone(&engine),
            Arc::clone(&log_sink_dyn),
            None,
            &ctx,
            Instant::now(),
        )
        .with_billing(
            Arc::clone(&auth_store_dyn),
            Arc::clone(&price_catalog),
            None,
        );
        let st = g.state_mut();
        st.dispatched = true;
        st.requested_model = "claude-sonnet-4-6".to_owned();
        st.upstream_model = Some("claude-sonnet-4-6".to_owned());
        st.via_str = Some("crag-uds");
        st.target_channel = Some(TargetChannel::CcNativeCrag);
        st.observe_usage(&FlatUsage {
            input_tokens: Some(999),
            ..Default::default()
        });
        st.reset_attempt_observed_billing();
    }
    let rows = log_sink.take_usage_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, 0);
    assert_eq!(rows[0].total_cost, None);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(auth_store.take_deltas().is_empty());

    {
        let mut g = ClientCancelDropGuard::new(
            Arc::clone(&engine),
            Arc::clone(&log_sink_dyn),
            None,
            &ctx,
            Instant::now(),
        )
        .with_billing(
            Arc::clone(&auth_store_dyn),
            Arc::clone(&price_catalog),
            None,
        );
        let st = g.state_mut();
        st.dispatched = true;
        st.requested_model = "claude-sonnet-4-6".to_owned();
        st.upstream_model = Some("claude-sonnet-4-6".to_owned());
        st.via_str = Some("crag-uds");
        st.target_channel = Some(TargetChannel::CcNativeCrag);
        st.observe_usage(&FlatUsage {
            input_tokens: Some(500),
            ..Default::default()
        });
        st.mark_finalized();
    }
    assert!(log_sink.take_usage_rows().is_empty());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(auth_store.take_deltas().is_empty());
}

pub(super) async fn crag_uds_cancel_billing_non_stream_native_and_decoded_and_pre_commit_verified()
{
    use http_body_util::{BodyExt, StreamBody};
    use hyper::body::Frame;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, ManualClock};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, SystemPromptMode, WeightTierMode,
    };

    struct AllowLicense;
    impl gateway_risk::CragLicenseVerifier for AllowLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    struct TempFileDrop(std::path::PathBuf);
    impl Drop for TempFileDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    struct CancelVmFleet {
        vm: gateway_store::VmRuntimeRecord,
    }
    impl FleetSnapshotStore for CancelVmFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: json!({
                    "compatibility": { "claude_code_only": false },
                    "failover": { "stream_keepalive_ms": 120 }
                }),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            (self.vm.vm_id.as_str() == id).then(|| Arc::new(self.vm.clone()))
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            vec![Arc::new(self.vm.clone())]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("uds-cancel-tok"))
        }
    }

    let uds_path =
        std::env::temp_dir().join(format!("crag-cancel-bill-{}.sock", uuid::Uuid::new_v4()));
    let _ = std::fs::remove_file(&uds_path);
    let _uds_guard = TempFileDrop(uds_path.clone());
    let uds_listener = tokio::net::UnixListener::bind(&uds_path).unwrap();

    let next_chunks: Arc<std::sync::Mutex<std::collections::VecDeque<Vec<Bytes>>>> =
        Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let chunk_sent_notify = Arc::new(tokio::sync::Notify::new());
    let next_chunks_srv = Arc::clone(&next_chunks);
    let chunk_sent_srv = Arc::clone(&chunk_sent_notify);

    let uds_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = uds_listener.accept().await {
            let queue = Arc::clone(&next_chunks_srv);
            let sent = Arc::clone(&chunk_sent_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let queue = Arc::clone(&queue);
                    let sent = Arc::clone(&sent);
                    async move {
                        let _ = req.into_body().collect().await;
                        let chunks = queue.lock().unwrap().pop_front().unwrap_or_default();
                        let (tx, rx) = mpsc::channel::<Bytes>(8);
                        tokio::spawn(async move {
                            for chunk in chunks {
                                if chunk.is_empty() {
                                    return;
                                }
                                if tx.send(chunk).await.is_err() {
                                    return;
                                }
                            }
                            sent.notify_one();
                            tx.closed().await;
                        });
                        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
                            rx.recv().await.map(|b| {
                                (
                                    Ok::<Frame<Bytes>, std::convert::Infallible>(Frame::data(b)),
                                    rx,
                                )
                            })
                        });
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(StreamBody::new(body_stream))
                                .unwrap(),
                        )
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let build_runner = |delivery_mode: SseMode| {
        let clock = Arc::new(ManualClock::new(40_000));
        let engine = Arc::new(SchedulerEngine::with_clock(
            EngineOptions::default(),
            Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
        ));
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-crag-cancel"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: NodeKey::from("claude_vm:vm-crag-cancel"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-crag-cancel"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    system_prompt_mode: SystemPromptMode::Passthrough,
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("claude_vm:vm-crag-cancel"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-crag-cancel"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(CancelVmFleet {
            vm: gateway_store::VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-crag-cancel"),
                node_key: NodeKey::from("claude_vm:vm-crag-cancel"),
                account_id: Some(CompactString::const_new("acct-crag-cancel")),
                dataplane: CompactString::const_new("crag"),
                kernel_socket: Some(uds_path.clone()),
                worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
                status: CompactString::const_new("running"),
                ..Default::default()
            },
        });
        let auth_store = Arc::new(CaptureBillingAuthStore::new());
        let auth_dyn: Arc<dyn gateway_store::AuthStore> = auth_store.clone();
        let log_sink = Arc::new(CaptureLogSink::new());
        let log_dyn: Arc<dyn gateway_store::LogSink> = log_sink.clone();
        let crag_client = Arc::new(crate::crag_uds::CragUdsClient::new(
            std::env::temp_dir(),
            Arc::clone(&fleet),
            Arc::new(AllowLicense),
        ));
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            auth_dyn,
            fleet,
            log_dyn,
            Arc::new(QaAllowAllGate),
            crag_client,
            Arc::new(crate::api_direct::ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode,
                native_handoff_v1: false,
                stream_channel_capacity: 8,
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );
        (runner, engine, auth_store, log_sink)
    };

    let make_req = |req_id: &str, body: Value| UnifiedRequestContext {
        request_id: CompactString::from(req_id),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
        api_key: gateway_store::ApiKeyAuthRecord {
            id: CompactString::const_new("key-crag-cancel"),
            owner_id: Some(CompactString::const_new("user-crag-cancel")),
            status: CompactString::const_new("active"),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: None,
    };

    let wait_for_delta = |auth_store: &Arc<CaptureBillingAuthStore>| {
        let store = Arc::clone(auth_store);
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let deltas = store.take_deltas();
                if !deltas.is_empty() {
                    return deltas;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Vec::new();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };

    {
        next_chunks.lock().unwrap().push_back(vec![Bytes::from_static(
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ns_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1500,\"output_tokens\":1,\"cache_read_input_tokens\":4000,\"cache_creation_input_tokens\":600,\"cache_creation\":{\"ephemeral_5m_input_tokens\":200,\"ephemeral_1h_input_tokens\":400},\"service_tier\":\"standard\"}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
            )
            .as_bytes(),
        )]);
        let (runner, _engine, auth_store, log_sink) = build_runner(SseMode::Realtime);
        let req = make_req(
            "req-crag-ns-native-cancel",
            json!({
                "model": "claude-sonnet-4-6",
                "stream": false,
                "max_tokens": 64000,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        );
        let mut fut = Box::pin(runner.execute_unified(req));
        tokio::select! {
            res = &mut fut => panic!("non-stream mock stayed open, should not complete: {:?}", res.err()),
            _ = async {
                chunk_sent_notify.notified().await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            } => {}
        }
        drop(fut);

        let rows = log_sink.take_usage_rows();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, Some(499));
        assert_eq!(row.final_state.as_deref(), Some("cancelled"));
        assert_eq!(row.error_code.as_deref(), Some("client_cancelled"));
        assert_eq!(row.via.as_deref(), Some("crag-uds"));
        assert_eq!(row.stream, Some(0));
        assert_eq!(row.input_tokens, 1_500);
        assert_eq!(row.output_tokens, 1);
        assert_eq!(row.cache_read_tokens, 4_000);
        assert_eq!(row.cache_creation_tokens, Some(600));
        assert_eq!(row.cache_creation_5m_tokens, 200);
        assert_eq!(row.cache_creation_1h_tokens, 400);
        assert!(row.total_cost.unwrap_or(0.0) > 0.0);
        let deltas = wait_for_delta(&auth_store).await;
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 1_500);
        assert_eq!(deltas[0].tokens_out, 1);
        assert_eq!(deltas[0].cache_read, 4_000);
        assert_eq!(deltas[0].cache_write, 600);
    }

    {
        next_chunks.lock().unwrap().push_back(vec![Bytes::from_static(
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ver_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":2200,\"output_tokens\":1,\"cache_read_input_tokens\":8000}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":45}}\n\n",
            )
            .as_bytes(),
        )]);
        let (runner, _engine, auth_store, log_sink) = build_runner(SseMode::Verified);
        let req = make_req(
            "req-crag-verified-precommit-cancel",
            json!({
                "model": "claude-sonnet-4-6",
                "stream": true,
                "max_tokens": 64000,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        );
        let mut fut = Box::pin(runner.execute_unified(req));
        tokio::select! {
            res = &mut fut => panic!("verified pre-commit mock stayed open, should not complete: {:?}", res.err()),
            _ = async {
                chunk_sent_notify.notified().await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            } => {}
        }
        drop(fut);

        let rows = log_sink.take_usage_rows();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, Some(499));
        assert_eq!(row.final_state.as_deref(), Some("cancelled"));
        assert_eq!(row.via.as_deref(), Some("crag-uds"));
        assert_eq!(row.stream, Some(1));
        assert_eq!(row.input_tokens, 2_200);
        assert_eq!(row.output_tokens, 45);
        assert_eq!(row.cache_read_tokens, 8_000);
        assert!(row.total_cost.unwrap_or(0.0) > 0.0);
        let deltas = wait_for_delta(&auth_store).await;
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 2_200);
        assert_eq!(deltas[0].tokens_out, 45);
        assert_eq!(deltas[0].cache_read, 8_000);
    }

    {
        next_chunks.lock().unwrap().push_back(vec![Bytes::from_static(
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_dec_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":900,\"output_tokens\":1,\"cache_read_input_tokens\":300}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
            )
            .as_bytes(),
        )]);
        let (runner, _engine, auth_store, log_sink) = build_runner(SseMode::Realtime);
        let req = make_req(
            "req-crag-ns-decoded-cancel",
            json!({
                "model": "claude-sonnet-4-6",
                "stream": false,
                "max_tokens": 256,
                "stop_sequences": ["DONE"],
                "messages": [{"role": "user", "content": "hi"}]
            }),
        );
        let mut fut = Box::pin(runner.execute_unified(req));
        tokio::select! {
            res = &mut fut => panic!("decoded non-stream mock stayed open, should not complete: {:?}", res.err()),
            _ = async {
                chunk_sent_notify.notified().await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            } => {}
        }
        drop(fut);

        let rows = log_sink.take_usage_rows();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, Some(499));
        assert_eq!(row.final_state.as_deref(), Some("cancelled"));
        assert_eq!(row.via.as_deref(), Some("crag-uds"));
        assert_eq!(row.input_tokens, 900);
        assert_eq!(row.output_tokens, 1);
        assert_eq!(row.cache_read_tokens, 300);
        assert!(row.total_cost.unwrap_or(0.0) > 0.0);
        let deltas = wait_for_delta(&auth_store).await;
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 900);
        assert_eq!(deltas[0].tokens_out, 1);
        assert_eq!(deltas[0].cache_read, 300);
    }

    {
        next_chunks
            .lock()
            .unwrap()
            .push_back(vec![Bytes::from_static(
                b"event: ping\ndata: {\"type\":\"ping\"}\n\n",
            )]);
        let (runner, _engine, auth_store, log_sink) = build_runner(SseMode::Realtime);
        let req = make_req(
            "req-crag-precommit-no-usage-cancel",
            json!({
                "model": "claude-sonnet-4-6",
                "stream": true,
                "max_tokens": 64000,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        );
        let mut fut = Box::pin(runner.execute_unified(req));
        tokio::select! {
            res = &mut fut => panic!("ping-only mock stayed open, should not complete: {:?}", res.err()),
            _ = async {
                chunk_sent_notify.notified().await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            } => {}
        }
        drop(fut);

        let rows = log_sink.take_usage_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Some(499));
        assert_eq!(rows[0].input_tokens, 0);
        assert_eq!(rows[0].output_tokens, 0);
        assert_eq!(rows[0].total_cost, None);
        assert_eq!(rows[0].actual_cost, None);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(auth_store.take_deltas().is_empty());
    }

    for eof in [true, false] {
        for interrupt in [false, true] {
            let frame = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_part\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":1500,\"output_tokens\":1}}}\n\n";
            let chunk = if eof { frame.trim_end() } else { frame };
            next_chunks
                .lock()
                .unwrap()
                .push_back(vec![Bytes::from_static(chunk.as_bytes()), Bytes::new()]);
            let (runner, _, store, sink) = build_runner(SseMode::Realtime);
            store
                .pause_flush
                .store(interrupt, std::sync::atomic::Ordering::SeqCst);
            let req = make_req(
                "req-raw-closed",
                json!({
                    "model":"claude-sonnet-4-6", "stream":true, "max_tokens":64000,
                    "messages":[{"role":"user","content":"hi"}]
                }),
            );
            let mut request = Box::pin(CLOSE_RAW_RECEIVER.scope((), runner.execute_unified(req)));
            tokio::select! {
                result = &mut request => {
                    assert!(!interrupt);
                    assert!(matches!(result, Err(GatewayError::Proto(gateway_proto::ProtoError::DownstreamClosed))));
                }
                _ = store.flushing.notified(), if interrupt => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("missing raw cancellation eof={eof}"),
            }
            drop(request);
            store.resume.notify_one();
            if interrupt {
                tokio::time::timeout(Duration::from_secs(2), store.flushed.notified())
                    .await
                    .expect("cancelled request must finish its original billing write");
            }
            let rows = sink.take_usage_rows();
            let deltas = store.take_deltas();
            eprintln!(
                "eof={eof} interrupt={interrupt} rows={} costs={:?}",
                rows.len(),
                deltas.iter().map(|d| d.cost_usd).collect::<Vec<_>>()
            );
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].status, Some(499));
            assert_eq!(deltas.len(), 1);
            assert_eq!((deltas[0].tokens_in, deltas[0].tokens_out), (1500, 1));
            assert!((deltas[0].cost_usd - 0.004515).abs() < 1e-10);
            assert_eq!(rows[0].actual_cost, Some(deltas[0].cost_usd));
        }
    }
    uds_handle.abort();
}

pub(super) async fn craggemini_cancel_billing_stream_and_non_stream() {
    use http_body_util::{BodyExt, Full, StreamBody};
    use hyper::body::Frame;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, ManualClock};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, GeminiTurnBinding, MemberRole,
        NodeCapacityConfig, PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    struct AllowLicense;
    impl gateway_risk::CragLicenseVerifier for AllowLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    struct TempDirDrop(std::path::PathBuf);
    impl Drop for TempDirDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct GemCancelFleet {
        vm: gateway_store::VmRuntimeRecord,
    }
    impl FleetSnapshotStore for GemCancelFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: json!({
                    "failover": { "stream_keepalive_ms": 120 }
                }),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            (self.vm.vm_id.as_str() == id).then(|| Arc::new(self.vm.clone()))
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            vec![Arc::new(self.vm.clone())]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("gem-cancel-tok"))
        }
    }

    let tmp_dir =
        std::env::temp_dir().join(format!("craggemini-cancel-bill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let _tmp_guard = TempDirDrop(tmp_dir.clone());
    let sock_path = tmp_dir.join("craggemini.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();

    let next_chunks: Arc<std::sync::Mutex<std::collections::VecDeque<Vec<Bytes>>>> =
        Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let chunk_sent_notify = Arc::new(tokio::sync::Notify::new());
    let second_chunk = Arc::new(tokio::sync::Notify::new());
    let release_second = Arc::clone(&second_chunk);
    let next_chunks_srv = Arc::clone(&next_chunks);
    let chunk_sent_srv = Arc::clone(&chunk_sent_notify);

    let srv_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let queue = Arc::clone(&next_chunks_srv);
            let release = Arc::clone(&release_second);
            let sent = Arc::clone(&chunk_sent_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let queue = Arc::clone(&queue);
                    let release = Arc::clone(&release);
                    let sent = Arc::clone(&sent);
                    async move {
                        let path = req.uri().path().to_owned();
                        let _ = req.into_body().collect().await;
                        if path == "/infer-admit" {
                            let resp = http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(
                                    Full::new(Bytes::from_static(br#"{"allowed":true}"#))
                                        .map_err(|never| match never {})
                                        .boxed(),
                                )
                                .unwrap();
                            return Ok::<_, std::convert::Infallible>(resp);
                        }
                        if path.starts_with("/infer-target") {
                            let resp = http::Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .header("content-type", "application/json")
                                .body(
                                    Full::new(Bytes::from_static(br#"{"direct":false}"#))
                                        .map_err(|never| match never {})
                                        .boxed(),
                                )
                                .unwrap();
                            return Ok::<_, std::convert::Infallible>(resp);
                        }
                        if path.ends_with("/cancel") {
                            let resp = http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(
                                    Full::new(Bytes::from_static(br#"{"cancelled":true}"#))
                                        .map_err(|never| match never {})
                                        .boxed(),
                                )
                                .unwrap();
                            return Ok::<_, std::convert::Infallible>(resp);
                        }
                        if path == "/internal/health" {
                            let resp = http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(
                                    Full::new(Bytes::from_static(br#"{"ok":true}"#))
                                        .map_err(|never| match never {})
                                        .boxed(),
                                )
                                .unwrap();
                            return Ok::<_, std::convert::Infallible>(resp);
                        }
                        let chunks = queue.lock().unwrap().pop_front().unwrap_or_default();
                        let (tx, rx) = mpsc::channel::<Bytes>(8);
                        tokio::spawn(async move {
                            for (index, chunk) in chunks.into_iter().enumerate() {
                                if index == 1 {
                                    release.notified().await;
                                }
                                if tx.send(chunk).await.is_err() {
                                    return;
                                }
                            }
                            sent.notify_one();
                            tx.closed().await;
                        });
                        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
                            rx.recv().await.map(|b| {
                                (
                                    Ok::<Frame<Bytes>, std::convert::Infallible>(Frame::data(b)),
                                    rx,
                                )
                            })
                        });
                        let resp = http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(
                                StreamBody::new(body_stream)
                                    .map_err(|never| match never {})
                                    .boxed(),
                            )
                            .unwrap();
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let build_runner = || {
        let clock = Arc::new(ManualClock::new(50_000));
        let engine = Arc::new(SchedulerEngine::with_clock(
            EngineOptions {
                lease_ttl_ms: 120,
                ..Default::default()
            },
            Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
        ));
        engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
        let mut bindings = BTreeMap::new();
        bindings.insert(
            NodeKey::from("gemini_env:genv-cancel"),
            GeminiTurnBinding {
                credential_generation: None,
                api_key: false,
                resources: vec![crate::gemini_turn::digest("proxy:proxy-1")],
            },
        );
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-gem-cancel"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: NodeKey::from("gemini_env:genv-cancel"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-cancel"),
                    provider: Provider::Google,
                    protocol: Some(CompactString::const_new("gemini")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                }],
                gemini_turn_bindings: bindings,
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("gemini_env:genv-cancel"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-cancel"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        for node in engine.live_snapshot().nodes {
            engine.observe_health(scheduler_proto::HealthObserveRequest {
                node_key: node.node_key,
                source: "model_test".into(),
                http_status: Some(200),
                ..Default::default()
            });
        }
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(GemCancelFleet {
            vm: gateway_store::VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-cancel"),
                node_key: NodeKey::from("gemini_env:genv-cancel"),
                account_id: Some(CompactString::const_new("gem-acct-1")),
                proxy_id: Some(CompactString::const_new("proxy-1")),
                kernel_socket: Some(sock_path.clone()),
                worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
                status: CompactString::const_new("running"),
                ..Default::default()
            },
        });
        let api_direct = Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        ));
        let gemini_client = Arc::new(
            crate::craggemini_client::CragGeminiClient::new(
                tmp_dir.clone(),
                Arc::clone(&fleet),
                Arc::clone(&api_direct),
            )
            .with_host_socket(sock_path.clone())
            .with_craggemini_socket(sock_path.clone()),
        );
        let auth_store = Arc::new(CaptureBillingAuthStore::new());
        let auth_dyn: Arc<dyn gateway_store::AuthStore> = auth_store.clone();
        let log_sink = Arc::new(CaptureLogSink::new());
        let log_dyn: Arc<dyn gateway_store::LogSink> = log_sink.clone();
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            auth_dyn,
            Arc::clone(&fleet),
            log_dyn,
            Arc::new(QaAllowAllGate),
            Arc::new(crate::crag_uds::CragUdsClient::new(
                tmp_dir.clone(),
                fleet,
                Arc::new(AllowLicense),
            )),
            api_direct,
            FailoverConfig {
                stream_channel_capacity: 1,
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        )
        .with_gemini_client(gemini_client);
        (runner, engine, auth_store, log_sink)
    };

    let make_gem_req = |req_id: &str, stream: bool| {
        let path = if stream {
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        } else {
            "/v1beta/models/gemini-2.5-pro:generateContent"
        };
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: path.to_owned(),
            },
            method: "POST".to_owned(),
            path: path.to_owned(),
            headers: hdrs,
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
                }))
                .unwrap(),
            ),
            api_key: gateway_store::ApiKeyAuthRecord {
                id: CompactString::const_new("key-gem-cancel"),
                owner_id: Some(CompactString::const_new("user-gem-cancel")),
                status: CompactString::const_new("active"),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
                rate_multiplier: 1.0,
                ..Default::default()
            },
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        }
    };

    let wait_for_usage = |log_sink: &Arc<CaptureLogSink>| {
        let sink = Arc::clone(log_sink);
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let rows = sink.take_usage_rows();
                if !rows.is_empty() {
                    return rows;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Vec::new();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };

    let wait_for_delta = |auth_store: &Arc<CaptureBillingAuthStore>| {
        let store = Arc::clone(auth_store);
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let deltas = store.take_deltas();
                if !deltas.is_empty() {
                    return deltas;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Vec::new();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };

    {
        next_chunks.lock().unwrap().push_back(vec![Bytes::from_static(
            b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"partial\"}]}}],\"usageMetadata\":{\"promptTokenCount\":1200,\"cachedContentTokenCount\":400,\"candidatesTokenCount\":30,\"thoughtsTokenCount\":20,\"totalTokenCount\":1250}}\n\n",
        )]);
        let (runner, _engine, auth_store, log_sink) = build_runner();
        let mut fut = Box::pin(runner.execute_unified(make_gem_req("req-gem-ns-cancel", false)));
        tokio::select! {
            res = &mut fut => panic!("gem non-stream mock stayed open, should not complete: {:?}", res.err()),
            _ = async {
                chunk_sent_notify.notified().await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            } => {}
        }
        drop(fut);

        let rows = wait_for_usage(&log_sink).await;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, Some(499));
        assert_eq!(row.final_state.as_deref(), Some("cancelled"));
        assert_eq!(row.error_code.as_deref(), Some("client_cancelled"));
        assert_eq!(row.via.as_deref(), Some("craggemini"));
        assert_eq!(row.stream, Some(0));
        assert_eq!(row.input_tokens, 800);
        assert_eq!(row.output_tokens, 50);
        assert_eq!(row.cache_read_tokens, 400);
        assert!(row.total_cost.unwrap_or(0.0) > 0.0);
        let deltas = wait_for_delta(&auth_store).await;
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 800);
        assert_eq!(deltas[0].tokens_out, 50);
        assert_eq!(deltas[0].cache_read, 400);
    }

    {
        next_chunks.lock().unwrap().push_back(vec![Bytes::from_static(
            b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"chunk1\"}]}}],\"usageMetadata\":{\"promptTokenCount\":1000,\"cachedContentTokenCount\":250,\"candidatesTokenCount\":15,\"thoughtsTokenCount\":10,\"totalTokenCount\":1025}}\n\n",
        ), Bytes::from_static(b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"chunk2\"}]}}]}\n\n")]);
        let (runner, _engine, auth_store, log_sink) = build_runner();
        let outcome = runner
            .execute_unified(make_gem_req("req-gem-stream-usage-cancel", true))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut stream_resp) = outcome else {
            panic!("expected stream response");
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while stream_resp.body_rx.capacity() != 0 {
                tokio::task::yield_now().await;
            }
            second_chunk.notify_one();
            chunk_sent_notify.notified().await;
            let marks = || {
                log_sink
                    .stream_marks
                    .load(std::sync::atomic::Ordering::Relaxed)
            };
            let before = marks();
            while marks() < before + 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("heartbeat stalled while downstream was full");
        let first = tokio::time::timeout(Duration::from_secs(2), stream_resp.body_rx.recv())
            .await
            .unwrap();
        assert!(first.is_some());
        drop(stream_resp.body_rx);

        let rows = wait_for_usage(&log_sink).await;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, Some(499));
        assert_eq!(row.final_state.as_deref(), Some("cancelled"));
        assert_eq!(row.via.as_deref(), Some("craggemini"));
        assert_eq!(row.stream, Some(1));
        assert_eq!(row.input_tokens, 750);
        assert_eq!(row.output_tokens, 25);
        assert_eq!(row.cache_read_tokens, 250);
        assert!(row.total_cost.unwrap_or(0.0) > 0.0);
        let deltas = wait_for_delta(&auth_store).await;
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 750);
        assert_eq!(deltas[0].tokens_out, 25);
        assert_eq!(deltas[0].cache_read, 250);
    }

    {
        next_chunks.lock().unwrap().push_back(vec![Bytes::from_static(
            b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"no-usage-yet\"}]}}]}\n\n",
        )]);
        let (runner, _engine, auth_store, log_sink) = build_runner();
        let outcome = runner
            .execute_unified(make_gem_req("req-gem-stream-no-usage-cancel", true))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut stream_resp) = outcome else {
            panic!("expected stream response");
        };
        let first = tokio::time::timeout(Duration::from_secs(2), stream_resp.body_rx.recv())
            .await
            .unwrap();
        assert!(first.is_some());
        drop(stream_resp.body_rx);

        let rows = wait_for_usage(&log_sink).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Some(499));
        assert_eq!(rows[0].via.as_deref(), Some("craggemini"));
        assert_eq!(rows[0].input_tokens, 0);
        assert_eq!(rows[0].output_tokens, 0);
        assert_eq!(rows[0].total_cost, None);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(auth_store.take_deltas().is_empty());
    }

    srv_handle.abort();
}

pub(super) async fn intercept_propagates_across_all_four_usage_log_paths() {
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PASS_INTERCEPT: &str = r#"{"kind":"pass","by":"jev","keyword":"","rule":""}"#;
    const BLOCK_INTERCEPT: &str = r#"{"kind":"block","by":"jev","keyword":"abuse","rule":""}"#;

    struct StubLicense;
    impl gateway_risk::CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    struct ModeGate {
        block_mode: std::sync::atomic::AtomicBool,
        downgrade_mode: std::sync::atomic::AtomicBool,
        out_of_scope: std::sync::atomic::AtomicBool,
        reviews: AtomicUsize,
        write_backs: AtomicUsize,
        accounts: Mutex<Vec<Value>>,
    }

    #[async_trait::async_trait]
    impl gateway_risk::PreDispatchGate for ModeGate {
        async fn evaluate(
            &self,
            _: &gateway_risk::PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, gateway_risk::RiskError> {
            Ok(PreDispatchDecision::Allow)
        }

        fn applicability(
            &self,
            _: &gateway_risk::PreDispatchInput<'_>,
            _: bool,
        ) -> RiskApplicability {
            if self.out_of_scope.load(Ordering::SeqCst) {
                RiskApplicability::OutOfScope
            } else {
                RiskApplicability::InScope
            }
        }

        async fn record_upstream_400_refusal_or_session_ban(
            &self,
            _: &RiskPrincipal,
            _: &str,
            _: u16,
            _: Option<&str>,
            _: &str,
            _: Option<&str>,
        ) -> Result<Option<gateway_store::BanRecord>, gateway_risk::RiskError> {
            self.write_backs.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }

        async fn evaluate_for_selection(
            &self,
            input: &gateway_risk::PreDispatchInput<'_>,
            _: &PreDispatchBodyContext<'_>,
        ) -> Result<gateway_risk::PreDispatchSelectionOutcome, gateway_risk::RiskError> {
            self.reviews.fetch_add(1, Ordering::SeqCst);
            self.accounts
                .lock()
                .unwrap()
                .extend(input.account.as_deref().cloned());
            if self.downgrade_mode.load(Ordering::SeqCst) {
                return Ok(gateway_risk::PreDispatchSelectionOutcome {
                    decision: PreDispatchDecision::Downgrade {
                        pool_id: None,
                        model: Some(CompactString::const_new("claude-haiku-4-5")),
                        reason: CompactString::const_new("jev:model"),
                    },
                    intercept: Some(PASS_INTERCEPT.to_owned()),
                    block_labels: None,
                    refusal_kind: None,
                    block_details: None,
                });
            }
            if self.block_mode.load(Ordering::SeqCst) {
                Ok(gateway_risk::PreDispatchSelectionOutcome {
                    decision: PreDispatchDecision::Block {
                        http_status: 400,
                        code: CompactString::const_new("policy_blocked"),
                        message: "请求被协议拦截: 决策模型判定违规".to_owned(),
                    },
                    block_labels: None,
                    refusal_kind: None,
                    block_details: None,
                    intercept: Some(BLOCK_INTERCEPT.to_owned()),
                })
            } else {
                Ok(gateway_risk::PreDispatchSelectionOutcome {
                    decision: PreDispatchDecision::Allow,
                    block_labels: None,
                    refusal_kind: None,
                    block_details: None,
                    intercept: Some(PASS_INTERCEPT.to_owned()),
                })
            }
        }
    }

    let mode = Arc::new(AtomicUsize::new(0));
    let mode_srv = Arc::clone(&mode);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (base_url, srv_handle) = spawn_qa_mock_server(move |_req| {
        let cur = mode_srv.load(Ordering::SeqCst);
        hits_srv.fetch_add(1, Ordering::SeqCst);
        async move {
            match cur {
                0 => {
                    let reply = r#"{"id":"msg_ns","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#;
                    http::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(http_body_util::Full::new(Bytes::from(reply)))
                        .unwrap()
                }
                1 => {
                    let sse = concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_st\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":0}}}\n\n",
                        "event: content_block_start\n",
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
                        "event: content_block_stop\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    );
                    http::Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(http_body_util::Full::new(Bytes::from(sse)))
                        .unwrap()
                }
                _ => {
                    let err_body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad prompt parameter"}}"#;
                    http::Response::builder()
                        .status(400)
                        .header("content-type", "application/json")
                        .body(http_body_util::Full::new(Bytes::from(err_body)))
                        .unwrap()
                }
            }
        }
    })
    .await;

    let engine = Arc::new(SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-intercept"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("api_endpoint:ant-int"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ant-int"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 1,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 4,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: None,
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:ant-int"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ant-int"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let fleet = Arc::new(QaTestFleetStore {
        routing: Value::Null,
        endpoints: vec![make_qa_endpoint("ant-int", &base_url, "anthropic", true)],
    });
    let log_sink = Arc::new(CaptureLogSink::new());
    let gate = Arc::new(ModeGate {
        block_mode: std::sync::atomic::AtomicBool::new(false),
        downgrade_mode: std::sync::atomic::AtomicBool::new(false),
        out_of_scope: std::sync::atomic::AtomicBool::new(false),
        reviews: AtomicUsize::new(0),
        write_backs: AtomicUsize::new(0),
        accounts: Mutex::new(Vec::new()),
    });
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        log_sink.clone(),
        gate.clone(),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet,
            Arc::new(StubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );

    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-int"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };

    let wait_for_usage = |sink: Arc<CaptureLogSink>| async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let rows = sink.take_usage_rows();
            if !rows.is_empty() {
                return rows;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for usage log row"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    let make_anthropic_req = |req_id: &'static str, stream: bool| UnifiedRequestContext {
        request_id: CompactString::const_new(req_id),
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        headers: HeaderMap::new(),
        raw_body: Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "stream": stream,
                "max_tokens": 64,
                "messages": [{ "role": "user", "content": "hello" }]
            }))
            .unwrap(),
        ),
        api_key: api_key.clone(),
        client_ip: None,
        device_id: None,
    };

    mode.store(0, Ordering::SeqCst);
    let out_ns = runner
        .execute_unified(make_anthropic_req("req-int-nonstream", false))
        .await
        .unwrap();
    assert!(matches!(out_ns, UnifiedExecutionOutcome::Immediate(r) if r.status.as_u16() == 200));
    let rows_ns = wait_for_usage(Arc::clone(&log_sink)).await;
    assert_eq!(rows_ns.len(), 1);
    assert_eq!(rows_ns[0].intercept.as_deref(), Some(PASS_INTERCEPT));

    mode.store(0, Ordering::SeqCst);
    let out_ns_col = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-int-nonstream-collected"),
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "stream": false,
                    "messages": [{ "role": "user", "content": "hello" }]
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(out_ns_col, UnifiedExecutionOutcome::Immediate(r) if r.status.as_u16() == 200)
    );
    let rows_ns_col = wait_for_usage(Arc::clone(&log_sink)).await;
    assert_eq!(rows_ns_col.len(), 1);
    assert_eq!(rows_ns_col[0].intercept.as_deref(), Some(PASS_INTERCEPT));

    mode.store(1, Ordering::SeqCst);
    let out_raw = runner
        .execute_unified(make_anthropic_req("req-int-stream-raw", true))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut stream_raw) = out_raw else {
        panic!("expected streaming response for raw SSE path");
    };
    while stream_raw.body_rx.recv().await.is_some() {}
    let rows_raw = wait_for_usage(Arc::clone(&log_sink)).await;
    assert_eq!(rows_raw.len(), 1);
    assert_eq!(rows_raw[0].intercept.as_deref(), Some(PASS_INTERCEPT));

    mode.store(1, Ordering::SeqCst);
    let out_dec = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-int-stream-decoded"),
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "stream": true,
                    "messages": [{ "role": "user", "content": "hello" }]
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut stream_dec) = out_dec else {
        panic!("expected streaming response for decoded stream path");
    };
    while stream_dec.body_rx.recv().await.is_some() {}
    let rows_dec = wait_for_usage(Arc::clone(&log_sink)).await;
    assert_eq!(rows_dec.len(), 1);
    assert_eq!(rows_dec[0].intercept.as_deref(), Some(PASS_INTERCEPT));

    mode.store(2, Ordering::SeqCst);
    let out_err = runner
        .execute_unified(make_anthropic_req("req-int-terminal-err", false))
        .await
        .unwrap();
    assert!(matches!(out_err, UnifiedExecutionOutcome::Immediate(r) if r.status.as_u16() == 400));
    let rows_err = wait_for_usage(Arc::clone(&log_sink)).await;
    assert_eq!(rows_err.len(), 1);
    assert_eq!(rows_err[0].intercept.as_deref(), Some(PASS_INTERCEPT));

    assert_eq!(gate.write_backs.load(Ordering::SeqCst), 1);

    gate.out_of_scope.store(true, Ordering::SeqCst);
    let out_scope = runner
        .execute_unified(make_anthropic_req("req-int-out-of-scope", false))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(out_scope) = out_scope else {
        panic!("expected immediate upstream 400");
    };
    assert!(String::from_utf8_lossy(&out_scope.body).contains("bad prompt parameter"));
    assert_eq!(gate.write_backs.load(Ordering::SeqCst), 1);
    gate.out_of_scope.store(false, Ordering::SeqCst);
    wait_for_usage(Arc::clone(&log_sink)).await;

    mode.store(0, Ordering::SeqCst);
    gate.downgrade_mode.store(true, Ordering::SeqCst);
    let (reviews, dispatched) = (
        gate.reviews.load(Ordering::SeqCst),
        hits.load(Ordering::SeqCst),
    );
    let out_down = runner
        .execute_unified(make_anthropic_req("req-int-downgrade", false))
        .await
        .unwrap();
    assert!(matches!(out_down, UnifiedExecutionOutcome::Immediate(r) if r.status.as_u16() == 200));
    assert_eq!(gate.reviews.load(Ordering::SeqCst), reviews + 1);
    assert_eq!(hits.load(Ordering::SeqCst), dispatched + 1);
    let rows_down = wait_for_usage(Arc::clone(&log_sink)).await;
    assert_eq!(
        rows_down[0].jev_state.as_deref(),
        Some("jev:model:model=claude-haiku-4-5")
    );
    assert_eq!(
        rows_down[0].upstream_model.as_deref(),
        Some("claude-haiku-4-5")
    );
    assert_eq!(engine.node_inflight("api_endpoint:ant-int"), 0);
    gate.downgrade_mode.store(false, Ordering::SeqCst);

    let account = gate.accounts.lock().unwrap().last().cloned().unwrap();
    assert_eq!(account["id"], "ant-int");
    assert_eq!(account["platform"], "anthropic");

    let dispatched = hits.load(Ordering::SeqCst);
    gate.block_mode.store(true, Ordering::SeqCst);
    let out_blk = runner
        .execute_unified(make_anthropic_req("req-int-pre-block", false))
        .await
        .unwrap();
    assert!(matches!(out_blk, UnifiedExecutionOutcome::Immediate(r) if r.status.as_u16() == 400));
    let rows_blk = wait_for_usage(Arc::clone(&log_sink)).await;
    assert_eq!(rows_blk.len(), 1);
    assert_eq!(rows_blk[0].intercept.as_deref(), Some(BLOCK_INTERCEPT));
    assert_eq!(rows_blk[0].vm_id.as_deref(), Some("ant-int"));
    assert_eq!(hits.load(Ordering::SeqCst), dispatched);
    assert_eq!(engine.node_inflight("api_endpoint:ant-int"), 0);

    srv_handle.abort();
}

#[tokio::test]
async fn zero_usage_request_quota_requires_success() {
    let store = Arc::new(CaptureBillingAuthStore::new());
    let auth: Arc<dyn gateway_store::AuthStore> = store.clone();
    let sink = Arc::new(CaptureLogSink::new());
    let logs: Arc<dyn LogSink> = sink.clone();
    let catalog = Arc::new(PriceCatalog::new());
    let ctx = UnifiedRequestContext {
        request_id: "stream-zero".into(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::new(),
        api_key: ApiKeyAuthRecord {
            id: "key-zero".into(),
            quota_requests: 1,
            rate_multiplier: 1.0,
            ..Default::default()
        },
        client_ip: None,
        device_id: None,
    };
    for (state, error, expected) in [
        ("", None, 1),
        ("verified", None, 1),
        ("incomplete", Some("stream_timeout"), 0),
        ("incomplete", None, 0),
        ("verified", Some("upstream_stream_error"), 0),
    ] {
        record_usage_and_billing_standalone(
            None,
            &auth,
            &logs,
            &catalog,
            None,
            &ctx,
            None,
            "claude-sonnet-4-6",
            "claude-sonnet-4-6",
            "vm-zero",
            "account-zero",
            TargetChannel::CcNativeCrag,
            &FlatUsage::default(),
            &ExtraBillingUsage::default(),
            true,
            None,
            false,
            None,
            150,
            None,
            UnifiedUsageLogMeta {
                final_state: state,
                error_code: error.map(str::to_owned),
                ..Default::default()
            },
        )
        .await;
        let rows = sink.take_usage_rows();
        let deltas = store.take_deltas();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].error_code.as_deref(), error);
        eprintln!(
            "state={state:?} error={error:?} deltas={} cost={:?}",
            deltas.len(),
            rows[0].actual_cost
        );
        assert_eq!(deltas.len(), expected);
        for delta in deltas {
            assert_eq!(delta.requests, 1);
            assert_eq!(delta.cost_usd, 0.0);
        }
    }
}

#[tokio::test]
async fn follow_client_fast_alias_bills_the_outbound_codex_tier() {
    let store = Arc::new(CaptureBillingAuthStore::new());
    let auth: Arc<dyn gateway_store::AuthStore> = store.clone();
    let sink = Arc::new(CaptureLogSink::new());
    let logs: Arc<dyn LogSink> = sink.clone();
    let catalog = Arc::new(PriceCatalog::new());
    let ctx = UnifiedRequestContext {
        request_id: "codex-tier".into(),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(br#"{"model":"gpt-5.4-fast","input":"hello"}"#),
        api_key: ApiKeyAuthRecord {
            id: "codex-tier-key".into(),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        client_ip: None,
        device_id: None,
    };
    let parsed = parse_inbound_normalized(&ctx.endpoint_kind, &ctx.raw_body, &ctx.headers).unwrap();
    let draft = AttemptDraft::from_shared(Arc::new(parsed));
    let mut slot = SlotContext::new(TargetChannel::CodexOAuth, "codex-tier");
    for (mapped, outbound, observed, expected, cost) in [
        (None, Some("priority"), Some("default"), "fast", 0.8),
        (Some("gpt-5.4"), None, Some("default"), "standard", 0.4),
        (Some("gpt-5.4"), None, None, "standard", 0.4),
    ] {
        slot.model_override = mapped.map(str::to_owned);
        let payload = CodexOAuthBuilder::new()
            .fill_payload(&draft, &slot)
            .unwrap();
        assert_eq!(payload.model, "gpt-5.4");
        assert_eq!(payload.service_tier.as_deref(), outbound);
        record_usage_and_billing_standalone(
            None,
            &auth,
            &logs,
            &catalog,
            None,
            &ctx,
            None,
            "gpt-5.4-fast",
            &payload.model,
            "vm-tier",
            "account-tier",
            TargetChannel::CodexOAuth,
            &FlatUsage {
                input_tokens: Some(100_000),
                output_tokens: Some(10_000),
                ..Default::default()
            },
            &ExtraBillingUsage::default(),
            true,
            None,
            false,
            None,
            150,
            None,
            UnifiedUsageLogMeta {
                upstream_service_tier: observed.map(str::to_owned),
                service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
                outbound_service_tier: payload.service_tier,
                ..Default::default()
            },
        )
        .await;
        let rows = sink.take_usage_rows();
        let deltas = store.take_deltas();
        assert_eq!((rows.len(), deltas.len()), (1, 1));
        eprintln!(
            "outbound={outbound:?} tier={:?} cost={}",
            rows[0].service_tier, deltas[0].cost_usd
        );
        assert_eq!(rows[0].service_tier.as_deref(), Some(expected));
        assert_eq!(rows[0].actual_cost, Some(cost));
        assert_eq!(deltas[0].cost_usd, cost);
    }
}

pub(super) async fn codex_billing_canonicalizes_openai_usage_account_and_fast_alias_priority() {
    let auth_store = Arc::new(CaptureBillingAuthStore::new());
    let auth_store_dyn: Arc<dyn gateway_store::AuthStore> = auth_store.clone();
    let log_sink = Arc::new(CaptureLogSink::new());
    let log_sink_dyn: Arc<dyn LogSink> = log_sink.clone();
    let price_catalog = Arc::new(PriceCatalog::new());

    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_codex_fast_1"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let make_ctx = |req_id: &str| UnifiedRequestContext {
        request_id: CompactString::from(req_id),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(br#"{"model":"gpt-5.5-fast","input":"hi"}"#),
        api_key: api_key.clone(),
        client_ip: None,
        device_id: None,
    };
    let usage = FlatUsage {
        input_tokens: Some(100_000),
        output_tokens: Some(10_000),
        cache_read_input_tokens: Some(20_000),
        ..FlatUsage::default()
    };

    for (req_id, inbound_tier) in [
        ("req_codex_fast_none", None),
        ("req_codex_fast_def", Some("default")),
    ] {
        record_usage_and_billing_standalone(
            None,
            &auth_store_dyn,
            &log_sink_dyn,
            &price_catalog,
            None,
            &make_ctx(req_id),
            None,
            "gpt-5.5-fast",
            "gpt-5.5",
            "vm-09",
            "acct-chatgpt-9",
            TargetChannel::CodexOAuth,
            &usage,
            &ExtraBillingUsage::default(),
            true,
            None,
            false,
            inbound_tier,
            420,
            None,
            UnifiedUsageLogMeta {
                outbound_service_tier: Some("priority".to_owned()),
                ..Default::default()
            },
        )
        .await;
    }

    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_codex_slot_only"),
        None,
        "gpt-5.5",
        "gpt-5.5",
        "vm-09",
        "vm-09",
        TargetChannel::CodexOAuth,
        &usage,
        &ExtraBillingUsage::default(),
        false,
        None,
        false,
        None,
        200,
        None,
        UnifiedUsageLogMeta::default(),
    )
    .await;

    let rows = log_sink.take_usage_rows();
    assert_eq!(rows.len(), 3);
    for idx in [0, 1] {
        assert_eq!(
            rows[idx].usage_account_id.as_deref(),
            Some("openai:acct-chatgpt-9")
        );
        assert_eq!(rows[idx].account_id.as_deref(), Some("acct-chatgpt-9"));
        assert_eq!(rows[idx].service_tier.as_deref(), Some("fast"));
        assert!(
            (rows[idx].total_cost.unwrap_or(0.0) - 2.025).abs() < 1e-6,
            "expected priority total_cost $2.025, got {:?}",
            rows[idx].total_cost
        );
    }
    assert_eq!(rows[2].usage_account_id, None);
    assert_eq!(rows[2].service_tier.as_deref(), Some("standard"));
    assert!((rows[2].total_cost.unwrap_or(0.0) - 0.81).abs() < 1e-6);

    let cancel_ctx = make_ctx("req_codex_fast_cancel");
    let cancel_billing = CancelledUsageBilling {
        auth_store: &auth_store_dyn,
        price_catalog: &price_catalog,
        inbound_json: None,
        target_channel: TargetChannel::CodexOAuth,
        observed_usage: Some(&usage),
        extra_billing: None,
        persona_hide: None,
        cache_ttl: None,
        fast_mode: false,
        service_tier: None,
        upstream_service_tier: None,
        service_tier_policy: gateway_ir::PoolServiceTierPolicy::FollowClient,
        outbound_service_tier: Some("priority"),
        service_tier_trace: None,
    };
    let _ = enqueue_client_cancelled_usage_log(
        None,
        &log_sink_dyn,
        None,
        &cancel_ctx,
        "gpt-5.5-fast",
        Some("gpt-5.5"),
        true,
        ResolvedRequestLog::default(),
        Instant::now(),
        Some("vm-09"),
        Some("acct-chatgpt-9"),
        Some("openai:acct-chatgpt-9"),
        Some("codex-kernel"),
        1,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        Some(cancel_billing),
    );
    let cancel_rows = log_sink.take_usage_rows();
    assert_eq!(cancel_rows.len(), 1);
    assert_eq!(
        cancel_rows[0].usage_account_id.as_deref(),
        Some("openai:acct-chatgpt-9")
    );
    assert_eq!(cancel_rows[0].service_tier.as_deref(), Some("fast"));
    assert!((cancel_rows[0].total_cost.unwrap_or(0.0) - 2.025).abs() < 1e-6);
}

pub(super) async fn pool_service_tier_policy_option_b_billing_cancel_and_trace_merge() {
    use super::super::billing_and_logging::{
        build_service_tier_trace, record_usage_and_billing_standalone,
    };
    use gateway_ir::PoolServiceTierPolicy;

    let price_catalog = Arc::new(PriceCatalog::new());
    let auth_store = Arc::new(CaptureBillingAuthStore::new());
    let auth_store_dyn: Arc<dyn gateway_store::AuthStore> = auth_store.clone();
    let log_sink = Arc::new(CaptureLogSink::new());
    let log_sink_dyn: Arc<dyn LogSink> = log_sink.clone();

    let usage = FlatUsage {
        input_tokens: Some(100_000),
        output_tokens: Some(10_000),
        cache_read_input_tokens: Some(20_000),
        ..Default::default()
    };
    let make_ctx = |req_id: &str| UnifiedRequestContext {
        request_id: CompactString::new(req_id),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::new(),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("key_tier_optb"),
            status: CompactString::const_new("active"),
            rate_multiplier: 1.5,
            ..Default::default()
        },
        client_ip: None,
        device_id: None,
    };

    // 1) force_fast sends priority, upstream echoes default -> Option B bills standard
    let trace_opt_b = build_service_tier_trace(
        PoolServiceTierPolicy::ForceFast,
        "gpt-5.5",
        None,
        Some("priority"),
        None,
    );
    let mut diag_with_ctx = AttemptDiagnostics::default();
    diag_with_ctx
        .error_details
        .insert("context_limit_observe".into(), json!({"observed": 123}));
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_ff_echo_default"),
        None,
        "gpt-5.5",
        "gpt-5.5",
        "vm-01",
        "acct-1",
        TargetChannel::CodexOAuth,
        &usage,
        &ExtraBillingUsage::default(),
        true,
        None,
        true,
        None,
        150,
        None,
        UnifiedUsageLogMeta {
            diagnostics: diag_with_ctx,
            upstream_service_tier: Some("default".to_owned()),
            service_tier_policy: PoolServiceTierPolicy::ForceFast,
            outbound_service_tier: Some("priority".to_owned()),
            service_tier_trace: trace_opt_b,
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    // 2) force_fast sends priority, no upstream echo -> bills fast (priority)
    let trace_no_echo = build_service_tier_trace(
        PoolServiceTierPolicy::ForceFast,
        "gpt-5.5",
        Some("default"),
        Some("priority"),
        None,
    );
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_ff_no_echo"),
        None,
        "gpt-5.5",
        "gpt-5.5",
        "vm-01",
        "acct-1",
        TargetChannel::CodexOAuth,
        &usage,
        &ExtraBillingUsage::default(),
        true,
        None,
        true,
        None,
        150,
        None,
        UnifiedUsageLogMeta {
            upstream_service_tier: None,
            service_tier_policy: PoolServiceTierPolicy::ForceFast,
            outbound_service_tier: Some("priority".to_owned()),
            service_tier_trace: trace_no_echo,
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    // 3) force_fast + client -fast alias + upstream echoes default -> Option B bills standard
    let direct_tier = super::super::billing_and_logging::resolve_effective_billing_service_tier(
        TargetChannel::CodexOAuth,
        "gpt-5.4-fast",
        "gpt-5.4",
        PoolServiceTierPolicy::ForceFast,
        Some("priority"),
        Some("default"),
        None,
    );
    assert_eq!(direct_tier, Some("default"));
    assert!(
        !super::super::billing_and_logging::resolve_effective_billing_fast_mode(
            PoolServiceTierPolicy::ForceFast,
            true,
            direct_tier,
        )
    );
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_ff_alias_echo_default"),
        None,
        "gpt-5.5-fast",
        "gpt-5.5",
        "vm-01",
        "acct-1",
        TargetChannel::CodexOAuth,
        &usage,
        &ExtraBillingUsage::default(),
        true,
        None,
        true,
        None,
        150,
        None,
        UnifiedUsageLogMeta {
            upstream_service_tier: Some("default".to_owned()),
            service_tier_policy: PoolServiceTierPolicy::ForceFast,
            outbound_service_tier: Some("priority".to_owned()),
            service_tier_trace: build_service_tier_trace(
                PoolServiceTierPolicy::ForceFast,
                "gpt-5.5-fast",
                None,
                Some("priority"),
                None,
            ),
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    // 3b) follow_client + client -fast alias + upstream echoes default -> bills fast (unchanged)
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_follow_alias_echo_default"),
        None,
        "gpt-5.5-fast",
        "gpt-5.5",
        "vm-01",
        "acct-1",
        TargetChannel::CodexOAuth,
        &usage,
        &ExtraBillingUsage::default(),
        true,
        None,
        true,
        None,
        150,
        None,
        UnifiedUsageLogMeta {
            upstream_service_tier: Some("default".to_owned()),
            service_tier_policy: PoolServiceTierPolicy::FollowClient,
            outbound_service_tier: Some("priority".to_owned()),
            service_tier_trace: build_service_tier_trace(
                PoolServiceTierPolicy::FollowClient,
                "gpt-5.5-fast",
                None,
                Some("priority"),
                None,
            ),
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    // 4) force_standard + client -fast alias -> MUST bill standard (plugs pricing.rs fallback too)
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_fs_alias"),
        None,
        "gpt-5.5-fast",
        "gpt-5.5",
        "vm-01",
        "acct-1",
        TargetChannel::CodexOAuth,
        &usage,
        &ExtraBillingUsage::default(),
        false,
        None,
        false,
        Some("priority"),
        120,
        None,
        UnifiedUsageLogMeta {
            upstream_service_tier: None,
            service_tier_policy: PoolServiceTierPolicy::ForceStandard,
            outbound_service_tier: None,
            service_tier_trace: build_service_tier_trace(
                PoolServiceTierPolicy::ForceStandard,
                "gpt-5.5-fast",
                Some("priority"),
                None,
                None,
            ),
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    // 5) follow_client with no client tier -> MUST NOT bloat error_details with service_tier_trace
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_follow_plain"),
        None,
        "gpt-5.5",
        "gpt-5.5",
        "vm-01",
        "acct-1",
        TargetChannel::CodexOAuth,
        &usage,
        &ExtraBillingUsage::default(),
        false,
        None,
        false,
        None,
        100,
        None,
        UnifiedUsageLogMeta {
            service_tier_policy: PoolServiceTierPolicy::FollowClient,
            outbound_service_tier: None,
            service_tier_trace: build_service_tier_trace(
                PoolServiceTierPolicy::FollowClient,
                "gpt-5.5",
                None,
                None,
                None,
            ),
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    let rows = log_sink.take_usage_rows();
    let deltas = auth_store.take_deltas();
    assert_eq!(rows.len(), 6);
    assert_eq!(deltas.len(), 6);
    for (row, delta) in rows.iter().zip(deltas.iter()) {
        assert!(
            (delta.cost_usd - row.actual_cost.unwrap_or(0.0)).abs() < 1e-12,
            "BillingDelta must match UsageLogRow actual_cost"
        );
    }

    assert_eq!(rows[0].service_tier.as_deref(), Some("standard"));
    assert_eq!(rows[0].upstream_service_tier.as_deref(), Some("default"));
    assert!((rows[0].total_cost.unwrap_or(0.0) - 0.81).abs() < 1e-6);
    let err0: Value = serde_json::from_str(rows[0].error_details.as_deref().unwrap()).unwrap();
    assert_eq!(err0["context_limit_observe"]["observed"], 123);
    assert_eq!(err0["service_tier_trace"]["policy"], "force_fast");
    assert_eq!(err0["service_tier_trace"]["outbound"], "priority");

    assert_eq!(rows[1].service_tier.as_deref(), Some("fast"));
    assert!((rows[1].total_cost.unwrap_or(0.0) - 2.025).abs() < 1e-6);

    assert_eq!(rows[2].service_tier.as_deref(), Some("standard"));
    assert!((rows[2].total_cost.unwrap_or(0.0) - 0.81).abs() < 1e-6);

    assert_eq!(rows[3].service_tier.as_deref(), Some("fast"));
    assert!((rows[3].total_cost.unwrap_or(0.0) - 2.025).abs() < 1e-6);

    assert_eq!(rows[4].service_tier.as_deref(), Some("standard"));
    assert!((rows[4].total_cost.unwrap_or(0.0) - 0.81).abs() < 1e-6);
    let err4: Value = serde_json::from_str(rows[4].error_details.as_deref().unwrap()).unwrap();
    assert_eq!(err4["service_tier_trace"]["policy"], "force_standard");
    assert_eq!(err4["service_tier_trace"]["outbound"], "standard");

    assert_eq!(rows[5].service_tier.as_deref(), Some("standard"));
    assert!(
        rows[5].error_details.is_none(),
        "plain follow_client request must not write service_tier_trace"
    );

    // 5b) is_unsupported_service_tier_400 classifier precision
    for (status, body) in [
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"Unsupported parameter: 'service_tier' value 'priority'"}}"#,
        ),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"Unknown parameter: 'service_tier'"}}"#,
        ),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","code":"invalid_value","message":"Invalid value: 'priority' for 'service_tier'"}}"#,
        ),
        (
            http::StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"error":{"message":"service_tier is not supported for this model"}}"#,
        ),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"This endpoint does not support service_tier"}}"#,
        ),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"service_tier is not available on this tier"}}"#,
        ),
    ] {
        assert!(
            super::super::attempt_prep::is_unsupported_service_tier_400(status, body),
            "expected true for {status} {body}"
        );
    }
    for (status, body) in [
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"Insufficient balance for priority service_tier"}}"#,
        ),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"Quota exceeded while serving service_tier=priority"}}"#,
        ),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"Temporary capacity limit for service_tier priority"}}"#,
        ),
        (
            http::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"Unsupported parameter: 'service_tier'"}}"#,
        ),
    ] {
        assert!(
            !super::super::attempt_prep::is_unsupported_service_tier_400(status, body),
            "expected false for {status} {body}"
        );
    }

    // 6) Cancel billing under force_standard (-fast alias) and force_fast (no echo vs default echo)
    let cancel_cases = [
        (
            "req_cancel_fs",
            "gpt-5.5-fast",
            PoolServiceTierPolicy::ForceStandard,
            None,
            None,
            "standard",
            0.81,
        ),
        (
            "req_cancel_ff_no_echo",
            "gpt-5.5",
            PoolServiceTierPolicy::ForceFast,
            Some("priority"),
            None,
            "fast",
            2.025,
        ),
        (
            "req_cancel_ff_echo_default",
            "gpt-5.5",
            PoolServiceTierPolicy::ForceFast,
            Some("priority"),
            Some("default"),
            "standard",
            0.81,
        ),
    ];
    for (req_id, req_model, policy, out_tier, up_tier, expect_tier, expect_cost) in cancel_cases {
        let trace = build_service_tier_trace(policy, req_model, None, out_tier, None);
        let cancel_ctx = make_ctx(req_id);
        let (delta, staged) = enqueue_client_cancelled_usage_log(
            None,
            &log_sink_dyn,
            None,
            &cancel_ctx,
            req_model,
            Some("gpt-5.5"),
            true,
            ResolvedRequestLog::default(),
            Instant::now(),
            Some("vm-01"),
            Some("acct-1"),
            Some("openai:acct-1"),
            Some("codex-uds"),
            1,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            Some(CancelledUsageBilling {
                auth_store: &auth_store_dyn,
                price_catalog: &price_catalog,
                inbound_json: None,
                target_channel: TargetChannel::CodexOAuth,
                observed_usage: Some(&usage),
                extra_billing: None,
                persona_hide: None,
                cache_ttl: None,
                fast_mode: out_tier == Some("priority"),
                service_tier: up_tier.or(out_tier),
                upstream_service_tier: up_tier,
                service_tier_policy: policy,
                outbound_service_tier: out_tier,
                service_tier_trace: trace.as_ref(),
            }),
        )
        .expect("cancelled usage delta");
        auth_store_dyn
            .record_billing_delta_with_stage(delta.clone(), staged)
            .await
            .unwrap();
        let rows = log_sink.take_usage_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].service_tier.as_deref(),
            Some(expect_tier),
            "{req_id}"
        );
        assert!(
            (rows[0].total_cost.unwrap_or(0.0) - expect_cost).abs() < 1e-6,
            "{req_id}: {:?}",
            rows[0].total_cost
        );
        assert!(
            (delta.cost_usd - rows[0].actual_cost.unwrap_or(0.0)).abs() < 1e-12,
            "{req_id}: cancel delta must match row actual_cost"
        );
        assert!(
            rows[0]
                .error_details
                .as_deref()
                .unwrap_or("")
                .contains("service_tier_trace")
        );
    }

    // 7) Speed-priced model (modes.fast, e.g. claude-opus-5-5) on ApiDirect(OpenAiResponses):
    //    - follow_client + client service_tier="fast" (sanitized to outbound None) keeps fast billing
    //    - force_fast + outbound priority + upstream echoes default -> Option B bills standard (normal + cancel)
    //    - force_standard + client service_tier="fast" -> bills standard
    let speed_usage = FlatUsage {
        input_tokens: Some(100_000),
        output_tokens: Some(10_000),
        ..Default::default()
    };
    let speed_base_input = |speed: Option<&str>| crate::pricing::UnifiedPricingInput {
        input_tokens: 100_000,
        output_tokens: 10_000,
        speed: speed.map(str::to_owned),
        channel: crate::pricing::PricingChannelContext {
            via: Some("api_direct".to_owned()),
            auth_method: Some("api_key".to_owned()),
        },
        ..Default::default()
    };
    let std_claude_cost = price_catalog
        .calculate_cost("claude-opus-5-5", &speed_base_input(None), 1.5, 0)
        .total_cost;
    let fast_claude_cost = price_catalog
        .calculate_cost("claude-opus-5-5", &speed_base_input(Some("fast")), 1.5, 0)
        .total_cost;
    assert!(
        fast_claude_cost > std_claude_cost,
        "claude-opus-5-5 must have distinct modes.fast pricing ({fast_claude_cost} vs {std_claude_cost})"
    );

    // 7a) follow_client: fast_mode=true preserved even when outbound service_tier is None
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_speed_follow_fast"),
        None,
        "claude-opus-5-5",
        "claude-opus-5-5",
        "ep-1",
        "ep-1",
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        &speed_usage,
        &ExtraBillingUsage::default(),
        false,
        None,
        true,
        Some("fast"),
        100,
        None,
        UnifiedUsageLogMeta {
            service_tier_policy: PoolServiceTierPolicy::FollowClient,
            outbound_service_tier: None,
            upstream_service_tier: None,
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    // 7b) force_fast + outbound priority + upstream echoes default -> Option B bills standard
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_speed_ff_echo_default"),
        None,
        "claude-opus-5-5",
        "claude-opus-5-5",
        "ep-1",
        "ep-1",
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        &speed_usage,
        &ExtraBillingUsage::default(),
        false,
        None,
        true,
        None,
        100,
        None,
        UnifiedUsageLogMeta {
            service_tier_policy: PoolServiceTierPolicy::ForceFast,
            outbound_service_tier: Some("priority".to_owned()),
            upstream_service_tier: Some("default".to_owned()),
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    // 7c) force_fast + outbound priority + no echo -> bills fast
    record_usage_and_billing_standalone(
        None,
        &auth_store_dyn,
        &log_sink_dyn,
        &price_catalog,
        None,
        &make_ctx("req_speed_ff_no_echo"),
        None,
        "claude-opus-5-5",
        "claude-opus-5-5",
        "ep-1",
        "ep-1",
        TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
        &speed_usage,
        &ExtraBillingUsage::default(),
        false,
        None,
        true,
        None,
        100,
        None,
        UnifiedUsageLogMeta {
            service_tier_policy: PoolServiceTierPolicy::ForceFast,
            outbound_service_tier: Some("priority".to_owned()),
            upstream_service_tier: None,
            ..UnifiedUsageLogMeta::default()
        },
    )
    .await;

    let speed_rows = log_sink.take_usage_rows();
    assert_eq!(speed_rows.len(), 3);
    assert_eq!(speed_rows[0].speed.as_deref(), Some("fast"));
    assert!((speed_rows[0].total_cost.unwrap_or(0.0) - fast_claude_cost).abs() < 1e-6);
    assert_eq!(speed_rows[1].speed.as_deref(), Some("standard"));
    assert!((speed_rows[1].total_cost.unwrap_or(0.0) - std_claude_cost).abs() < 1e-6);
    assert_eq!(speed_rows[2].speed.as_deref(), Some("fast"));
    assert!((speed_rows[2].total_cost.unwrap_or(0.0) - fast_claude_cost).abs() < 1e-6);

    // 7d) Cancel path under force_fast + upstream echoes default -> also bills standard
    let cancel_speed_ctx = make_ctx("req_speed_cancel_ff_echo_default");
    let (cancel_delta, cancel_staged) = enqueue_client_cancelled_usage_log(
        None,
        &log_sink_dyn,
        None,
        &cancel_speed_ctx,
        "claude-opus-5-5",
        Some("claude-opus-5-5"),
        true,
        ResolvedRequestLog::default(),
        Instant::now(),
        Some("ep-1"),
        Some("ep-1"),
        None,
        Some("api_direct"),
        1,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        Some(CancelledUsageBilling {
            auth_store: &auth_store_dyn,
            price_catalog: &price_catalog,
            inbound_json: None,
            target_channel: TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            observed_usage: Some(&speed_usage),
            extra_billing: None,
            persona_hide: None,
            cache_ttl: None,
            fast_mode: true,
            service_tier: Some("default"),
            upstream_service_tier: Some("default"),
            service_tier_policy: PoolServiceTierPolicy::ForceFast,
            outbound_service_tier: Some("priority"),
            service_tier_trace: None,
        }),
    )
    .expect("cancelled speed delta");
    auth_store_dyn
        .record_billing_delta_with_stage(cancel_delta.clone(), cancel_staged)
        .await
        .unwrap();
    let cancel_speed_rows = log_sink.take_usage_rows();
    assert_eq!(cancel_speed_rows.len(), 1);
    assert_eq!(cancel_speed_rows[0].speed.as_deref(), Some("standard"));
    assert!((cancel_speed_rows[0].total_cost.unwrap_or(0.0) - std_claude_cost).abs() < 1e-6);
}
