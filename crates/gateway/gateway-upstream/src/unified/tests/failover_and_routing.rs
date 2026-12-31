//! Scenario tests for `unified::tests` (failover_and_routing).

use super::super::*;
use super::support::{
    QaAllowAllGate, QaTestAuthStore, QaTestFleetStore, QaTestLogSink, StubFleetStore,
    make_qa_endpoint, spawn_qa_mock_server,
};

pub(super) fn collect_model_gated_nodes_checks_denied_states_and_allowlist() {
    let now = 1_700_000_000_000u64;
    let mut denied_map = BTreeMap::new();
    denied_map.insert("claude-opus-5-5".to_owned(), now + 60_000);

    let mut model_states = BTreeMap::new();
    model_states.insert(
        "claude-opus-5-5".to_owned(),
        gateway_store::ModelStateRecord {
            status: CompactString::const_new("cooldown"),
            cooldown_until_ms: Some(now + 60_000),
            reason: None,
        },
    );

    let fleet = StubFleetStore {
        vms: vec![
            Arc::new(gateway_store::VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-denied"),
                node_key: NodeKey::from("claude_vm:vm-denied"),
                model_denied_until: denied_map,
                ..Default::default()
            }),
            Arc::new(gateway_store::VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-state-cool"),
                node_key: NodeKey::from("claude_vm:vm-state-cool"),
                model_states,
                ..Default::default()
            }),
            Arc::new(gateway_store::VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-allowlist"),
                node_key: NodeKey::from("claude_vm:vm-allowlist"),
                allowed_models: vec![CompactString::const_new("claude-opus-5")],
                ..Default::default()
            }),
            Arc::new(gateway_store::VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-healthy"),
                node_key: NodeKey::from("claude_vm:vm-healthy"),
                allowed_models: vec![CompactString::const_new("claude-opus-5-5")],
                ..Default::default()
            }),
        ],
    };

    // `claude-opus-5` allowlist must NOT match `claude-opus-5-5` (exact parity with slot-model-gate.mjs).
    let gated = collect_model_gated_nodes_for_request(
        &fleet,
        "claude-opus-5-5",
        None,
        ModelFamily::Claude,
        now,
    );
    assert_eq!(
        gated,
        vec![
            NodeKey::from("claude_vm:vm-denied"),
            NodeKey::from("claude_vm:vm-state-cool"),
            NodeKey::from("claude_vm:vm-allowlist"),
        ]
    );

    // Dotted Claude alias `claude-opus-5.5` must match canonical `claude-opus-5-5` gates & allowlist.
    let gated_dotted = collect_model_gated_nodes_for_request(
        &fleet,
        "claude-opus-5.5",
        None,
        ModelFamily::Claude,
        now,
    );
    assert_eq!(gated_dotted, gated);

    // Explicit admin pin skips model-gate exclusion on the pinned node.
    let pin = NodeKey::from("claude_vm:vm-denied");
    let gated_with_pin = collect_model_gated_nodes_for_request(
        &fleet,
        "claude-opus-5-5",
        Some(&pin),
        ModelFamily::Claude,
        now,
    );
    assert!(!gated_with_pin.contains(&pin));
}

pub(super) fn anthropic_large_cold_estimation() {
    let routing_default = json!({});
    let short = br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}]}"#;
    let short_val: Value = serde_json::from_slice(short).unwrap();
    assert_eq!(
        estimate_anthropic_large_cold(short.len(), Some(&short_val), &routing_default)
            .for_attempt(1),
        (false, Some((short.len() as u64) / 4))
    );

    let big_text = "a".repeat(360_000);
    let cold_val = json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": big_text}]
    });
    let cold_len = serde_json::to_vec(&cold_val).unwrap().len();
    let (is_cold, est_cold) =
        estimate_anthropic_large_cold(cold_len, Some(&cold_val), &routing_default).for_attempt(1);
    assert!(is_cold);
    assert!(est_cold.unwrap() >= 100_000);

    let mut body = json!({
        "model": "claude-sonnet-4-6",
        "system": [{"type": "text", "text": big_text, "cache_control": {"type": "ephemeral"}}],
        "messages": [{"role": "user", "content": "short follow-up"}]
    });
    let estimate = |body: &Value| {
        let raw_len = serde_json::to_vec(body).unwrap().len();
        estimate_anthropic_large_cold(raw_len, Some(body), &routing_default)
    };
    // The first turn writes the prefix; it cannot assume a previous cache read.
    let first = estimate(&body);
    assert!(first.for_attempt(1).0);
    body["messages"] = json!([
        {"role":"user","content":"first"},
        {"role":"assistant","content":"ok"},
        {"role":"user","content":"short follow-up"}
    ]);
    let follow_up = estimate(&body);
    assert!(!follow_up.for_attempt(1).0);
    assert!(follow_up.for_attempt(1).1.unwrap() < 100);
    assert!(follow_up.for_attempt(2).0);
    assert!(follow_up.for_attempt(2).1.unwrap() >= 100_000);

    body["system"][0]["cache_control"] = Value::Null;
    body["tools"] = json!([{"name":"read","input_schema":{"type":"object","properties":{
        "cache_control":{"type":"string"}
    }}}]);
    assert!(estimate(&body).for_attempt(1).0);
    body["tools"] = json!([]);
    body["cache_control"] = json!({"type":"ephemeral"});
    assert!(estimate(&body).for_attempt(1).0);
    body["messages"][2]["content"] = json!([{
        "type":"text","text":"长".repeat(110_000),"cache_control":{"type":"ephemeral"}
    }]);
    body["system"][0]["cache_control"] = json!({"type":"ephemeral"});
    assert!(estimate(&body).for_attempt(1).0);
}

pub(super) fn resolve_legacy_allowed_node_keys_filters_api_endpoints_by_protocol_and_model() {
    let mut ep_oai = make_qa_endpoint("oai-1", "http://127.0.0.1:1", "openai_auto", true);
    ep_oai.prefix = Some("v1".to_owned());
    ep_oai
        .model_aliases
        .insert("gpt-5".to_owned(), vec!["gpt-5-2025".to_owned()]);
    let fleet = QaTestFleetStore {
        routing: Value::Null,
        endpoints: vec![
            make_qa_endpoint("anth-1", "http://127.0.0.1:1", "anthropic", true),
            make_qa_endpoint("gem-1", "http://127.0.0.1:1", "google", true),
            ep_oai,
            make_qa_endpoint("anth-off", "http://127.0.0.1:1", "anthropic", false),
        ],
    };

    let mut api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-api"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        ..Default::default()
    };
    assert_eq!(
        resolve_legacy_allowed_node_keys_for_request(
            &api_key,
            ModelFamily::Claude,
            Some(WireProtocol::Anthropic),
            Some("claude-sonnet-4-6"),
            &fleet,
        ),
        vec![NodeKey::from("api_endpoint:anth-1")]
    );
    assert_eq!(
        resolve_legacy_allowed_node_keys_for_request(
            &api_key,
            ModelFamily::Gemini,
            Some(WireProtocol::Gemini),
            Some("gemini-2.5-pro"),
            &fleet,
        ),
        vec![NodeKey::from("api_endpoint:gem-1")]
    );
    // Cross-protocol OpenAI wire -> Claude model routes strictly to Anthropic endpoint.
    assert_eq!(
        resolve_legacy_allowed_node_keys_for_request(
            &api_key,
            ModelFamily::Claude,
            Some(WireProtocol::OpenAiChat),
            Some("claude-sonnet-4-6"),
            &fleet,
        ),
        vec![NodeKey::from("api_endpoint:anth-1")]
    );
    // Unknown model falls back to inbound_proto.
    assert_eq!(
        resolve_legacy_allowed_node_keys_for_request(
            &api_key,
            ModelFamily::Other,
            Some(WireProtocol::Gemini),
            Some("custom-gem"),
            &fleet,
        ),
        vec![NodeKey::from("api_endpoint:gem-1")]
    );
    // Model alias + prefix filtering fails closed when model is not allowed.
    assert_eq!(
        resolve_legacy_allowed_node_keys_for_request(
            &api_key,
            ModelFamily::Openai,
            Some(WireProtocol::OpenAiResponses),
            Some("v1/gpt-5"),
            &fleet,
        ),
        vec![NodeKey::from("api_endpoint:oai-1")]
    );
    assert_eq!(
        resolve_legacy_allowed_node_keys_for_request(
            &api_key,
            ModelFamily::Openai,
            Some(WireProtocol::OpenAiResponses),
            Some("gpt-4o"),
            &fleet,
        ),
        vec![NodeKey::from(NO_ELIGIBLE_NODE_SENTINEL)]
    );

    // `all` category with explicit pins filters out mismatched protocol endpoints.
    api_key.tier_policy = Some(json!({
        "category": "all",
        "allowed_endpoints": ["anth-1", "gem-1"]
    }));
    api_key.allowed_vms = vec![CompactString::const_new("gem-1")];
    assert_eq!(
        resolve_legacy_allowed_node_keys_for_request(
            &api_key,
            ModelFamily::Claude,
            Some(WireProtocol::Anthropic),
            Some("claude-sonnet-4-6"),
            &fleet,
        ),
        vec![NodeKey::from("api_endpoint:anth-1")]
    );
}

pub(super) async fn execute_unified_non_2xx_429_retry_after_triggers_timed_cooldown_and_recovery() {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (base_url, srv_handle) = spawn_qa_mock_server(move |_req| {
        let n = hits_srv.fetch_add(1, Ordering::SeqCst);
        async move {
            if n < 2 {
                http::Response::builder()
                    .status(429)
                    .header("content-type", "application/json")
                    .header("retry-after", "2")
                    .header("anthropic-ratelimit-unified-5h-utilization", "0.72")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
                    )))
                    .unwrap()
            } else if n == 2 {
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#,
                    )))
                    .unwrap()
            } else {
                // CRAG's principal cooldown gate (6.0.46): a 429 that never went upstream.
                http::Response::builder()
                    .status(429)
                    .header("content-type", "application/json")
                    .header("retry-after", "2")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"type":"error","error":{"type":"rate_limit_error","message":"principal upstream rate limit active; retry after 2s","details":{"retry_after_sec":2,"error_scope":"principal_cooldown","cooldown_source":"crag_local_gate","cooldown_remaining_sec":2}}}"#,
                    )))
                    .unwrap()
            }
        }
    })
    .await;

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

    let clock = Arc::new(ManualClock::new(10_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-429"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("api_endpoint:anth-097"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("anth-097"),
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
                    max_concurrency: 2,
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:anth-097"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("anth-097"),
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

    let mut single_key_ep = make_qa_endpoint("anth-097", &base_url, "anthropic", true);
    single_key_ep.api_key_entries = vec![gateway_store::ApiEndpointKeyRecord {
        id: CompactString::const_new("key-097"),
        api_key: "sk-anth-097".to_owned(),
        ..Default::default()
    }];
    let fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": { "max_account_switches": 0 }
        }),
        endpoints: vec![single_key_ep.clone()],
    });
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(QaStubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let req_ctx = |req_id: &str| UnifiedRequestContext {
        request_id: CompactString::from(req_id),
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        headers: HeaderMap::new(),
        raw_body: Bytes::from(
            r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
        ),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("ak-429"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "api" })),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
            ..Default::default()
        },
        client_ip: None,
        device_id: None,
    };

    // 1) Non-switched single-node 429 (`max_account_switches = 0`): must release lease with
    //    `retry_after_sec = Some(2)` + `quota_headers`, enter timed cooldown (no sink), and
    //    answer the client with the pool-busy 429 (`client_canonical`) plus Retry-After.
    let out1 = runner.execute_unified(req_ctx("req-429-a")).await.unwrap();
    let plain_429_body = match &out1 {
        UnifiedExecutionOutcome::Immediate(resp) => resp.body.clone(),
        other => panic!("expected Immediate 429, got {other:?}"),
    };
    match out1 {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status.as_u16(), 429);
            assert!(String::from_utf8_lossy(&resp.body).contains("pool_overloaded"));
            assert_eq!(
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("2")
            );
        }
        other => panic!("expected Immediate 429 pool_overloaded, got {other:?}"),
    }
    let snap_cooling = engine.live_snapshot();
    let view_cooling = snap_cooling
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "api_endpoint:anth-097")
        .expect("node runtime present");
    assert!(view_cooling.schedulable);
    assert_eq!(
        view_cooling.availability_state,
        scheduler_proto::PoolAvailabilityState::Available
    );
    assert!(view_cooling.restricted);
    assert_eq!(view_cooling.restriction_until_ms, Some(12_000));
    assert_eq!(view_cooling.sink_seq, 0);
    assert!((view_cooling.quota_util_5h_pct - 72.0).abs() < 0.01);

    // Also test `switch_to` path (`max_account_switches = 1`): advance past first cooldown,
    // hit 429 on attempt 1, `switch_to` passes Retry-After: 2 to `health.rs`, then cools again.
    clock.advance_ms(2_100);
    // Swap routing to enable switching on the next fleet store.
    let fleet_switch = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": { "max_account_switches": 1 }
        }),
        endpoints: vec![single_key_ep],
    });
    let runner_switch = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet_switch.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet_switch,
            Arc::new(QaStubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let out2 = runner_switch
        .execute_unified(req_ctx("req-429-b"))
        .await
        .unwrap();
    match out2 {
        UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status.as_u16(), 429),
        other => panic!("expected Immediate 429 on exhausted switch, got {other:?}"),
    }
    let snap_after_switch = engine.live_snapshot();
    let view_after_switch = snap_after_switch
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "api_endpoint:anth-097")
        .expect("node runtime present");
    assert!(view_after_switch.schedulable);
    assert_eq!(
        view_after_switch.availability_state,
        scheduler_proto::PoolAvailabilityState::Available
    );
    assert!(view_after_switch.restricted);
    assert_eq!(view_after_switch.restriction_until_ms, Some(14_100));
    assert_eq!(view_after_switch.sink_seq, 0);

    // 2) Advance clock past `Retry-After`: endpoint immediately clears restriction and recovers to 200 OK.
    clock.advance_ms(2_100);
    let snap_recovered = engine.live_snapshot();
    let view_recovered = snap_recovered
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "api_endpoint:anth-097")
        .expect("node runtime present");
    assert!(view_recovered.schedulable);
    assert_eq!(
        view_recovered.availability_state,
        scheduler_proto::PoolAvailabilityState::Available
    );
    assert!(!view_recovered.restricted);
    let out3 = runner_switch
        .execute_unified(req_ctx("req-429-ok"))
        .await
        .unwrap();
    match out3 {
        UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status.as_u16(), 200),
        other => panic!("expected Immediate 200 after cooldown recovery, got {other:?}"),
    }

    // 3) A CRAG local-gate 429 gets the same client reply and the same scheduler cooldown as the
    //    plain upstream 429 above; only the attempt log keeps the gate's fields.
    let log_sink = Arc::new(super::support::CaptureLogSink::new());
    let runner_logged = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        log_sink.clone(),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet,
            Arc::new(QaStubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let out4 = runner_logged
        .execute_unified(req_ctx("req-429-gate"))
        .await
        .unwrap();
    match out4 {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status.as_u16(), 429);
            assert_eq!(resp.body, plain_429_body);
            assert_eq!(
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("2")
            );
        }
        other => panic!("expected Immediate 429 from the local gate, got {other:?}"),
    }
    let snap_gate = engine.live_snapshot();
    let view_gate = snap_gate
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "api_endpoint:anth-097")
        .expect("node runtime present");
    assert!(view_gate.restricted);
    assert_eq!(view_gate.restriction_until_ms, Some(16_200));
    assert_eq!(view_gate.sink_seq, 0);
    let attempts = log_sink.take_attempt_rows();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].error_scope.as_deref(), Some("upstream"));
    let details: Value =
        serde_json::from_str(attempts[0].error_details_json.as_deref().unwrap()).unwrap();
    assert_eq!(details["error_scope"], "principal_cooldown");
    assert_eq!(details["cooldown_source"], "crag_local_gate");
    assert_eq!(details["cooldown_remaining_sec"], 2);
    let usage_rows = log_sink.take_usage_rows();
    assert_eq!(usage_rows.len(), 1);
    let usage_details: Value =
        serde_json::from_str(usage_rows[0].error_details.as_deref().unwrap()).unwrap();
    assert_eq!(usage_details["error_scope"], "principal_cooldown");
    assert_eq!(usage_details["cooldown_source"], "crag_local_gate");
    assert_eq!(usage_details["cooldown_remaining_sec"], 2);
    assert_eq!(usage_details["cooldown_until"], "1970-01-01T00:00:16.200Z");
    srv_handle.abort();
}

pub(super) async fn execute_unified_keep_session_home_slot_busy_waits_emits_429_and_never_switches()
{
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

    let home_hits = Arc::new(AtomicUsize::new(0));
    let other_hits = Arc::new(AtomicUsize::new(0));
    // What `anth-home` answers next: 200, a plain 500, `runtime_queue_full` (503), the wrap
    // kernel's own no-capacity envelope (503), or that envelope marked
    // `x-should-failover: false` (503; any mode value but the ones named here).
    const KERNEL_NO_CAPACITY_MODE: u16 = 1;
    const KERNEL_NO_FAILOVER_MODE: u16 = 2;
    let home_status_mode = Arc::new(AtomicU16::new(503));

    let hh = Arc::clone(&home_hits);
    let hmode = Arc::clone(&home_status_mode);
    let (home_url, home_srv) = spawn_qa_mock_server(move |_req| {
        hh.fetch_add(1, Ordering::SeqCst);
        let mode = hmode.load(Ordering::SeqCst);
        async move {
            if mode == 503 {
                http::Response::builder()
                    .status(503)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"error":{"code":"runtime_queue_full","message":"runtime_queue_full"}}"#,
                    )))
                    .unwrap()
            } else if mode == 500 {
                http::Response::builder()
                    .status(500)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"error":{"type":"api_error","message":"home boom"}}"#,
                    )))
                    .unwrap()
            } else if mode == KERNEL_NO_CAPACITY_MODE || mode == KERNEL_NO_FAILOVER_MODE {
                let mut builder = http::Response::builder()
                    .status(503)
                    .header("content-type", "application/json");
                if mode == KERNEL_NO_FAILOVER_MODE {
                    builder = builder.header("x-should-failover", "false");
                }
                builder
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"ok":false,"error":{"type":"worker_error","code":"no_capacity","message":"no compatible capacity is currently available","status":503}}"#,
                    )))
                    .unwrap()
            } else {
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"id":"msg_home","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"home ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#,
                    )))
                    .unwrap()
            }
        }
    })
    .await;

    let oh = Arc::clone(&other_hits);
    let (other_url, other_srv) = spawn_qa_mock_server(move |_req| {
        oh.fetch_add(1, Ordering::SeqCst);
        async move {
            http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(
                    r#"{"id":"msg_other","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"other"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#,
                )))
                .unwrap()
        }
    })
    .await;

    struct QaStubLicense2;
    impl gateway_risk::CragLicenseVerifier for QaStubLicense2 {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-home-u"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: ["anth-home", "anth-other"]
                .into_iter()
                .map(|id| BackendNodeConfig {
                    node_key: NodeKey::from(format!("api_endpoint:{id}")),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::from(id),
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
                        max_concurrency: 2,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                })
                .collect(),
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: ["anth-home", "anth-other"]
                    .into_iter()
                    .enumerate()
                    .map(|(i, id)| PoolMemberConfig {
                        node_key: NodeKey::from(format!("api_endpoint:{id}")),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::from(id),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: (i + 1) as i32,
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": {
                "keep_session_home": true,
                "home_slot_busy_retry_ms": 8,
                "home_slot_busy_max_wait_ms": 35,
                "max_same_account_retries": 1,
                "same_account_retry_delay_ms": 5,
                "max_account_switches": 3
            }
        }),
        endpoints: vec![
            make_qa_endpoint("anth-home", &home_url, "anthropic", true),
            make_qa_endpoint("anth-other", &other_url, "anthropic", true),
        ],
    });
    let attempts = Arc::new(super::support::CaptureLogSink::new());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        attempts.clone(),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet,
            Arc::new(QaStubLicense2),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let mk_ctx = |req_id: &str| UnifiedRequestContext {
        request_id: CompactString::from(req_id),
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        headers: HeaderMap::from_iter([(
            http::header::HeaderName::from_static("x-session-id"),
            http::HeaderValue::from_static("550e8400-e29b-41d4-a716-446655440999"),
        )]),
        raw_body: Bytes::from(
            r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":16,"messages":[{"role":"user","content":"Inspect keep_session_home affinity."},{"role":"assistant","content":"Inspecting."},{"role":"user","content":"Continue waiting on home slot."}],"metadata":{"user_id":"550e8400-e29b-41d4-a716-446655440999"}}"#,
        ),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("ak-home"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "api" })),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
            ..Default::default()
        },
        client_ip: None,
        device_id: None,
    };

    // Prime session stick onto `api_endpoint:anth-home` (first turn committed 200 OK).
    home_status_mode.store(200, Ordering::SeqCst);
    let prime = runner.execute_unified(mk_ctx("req-prime")).await.unwrap();
    match prime {
        UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status.as_u16(), 200),
        other => panic!("expected 200 prime, got {other:?}"),
    }
    assert_eq!(home_hits.load(Ordering::SeqCst), 1);
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);

    let scheduler_session = attempts.take_usage_rows()[0]
        .scheduler_session_id
        .clone()
        .expect("stable scheduler session");

    // A) Continuing turn with `runtime_queue_full` retries `anth-home`, never touches `anth-other`,
    //    and returns 429 `pool_overloaded` / `session_home_slot_busy` after `max_wait_ms`.
    home_hits.store(0, Ordering::SeqCst);
    home_status_mode.store(503, Ordering::SeqCst);
    let out_busy = runner.execute_unified(mk_ctx("req-busy")).await.unwrap();
    match out_busy {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status.as_u16(), 429);
            assert_eq!(
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("1")
            );
            let v: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(v["error"]["code"], "pool_overloaded");
            assert_eq!(v["error"]["details"]["reason"], "session_home_slot_busy");
        }
        other => panic!("expected Immediate 429, got {other:?}"),
    }
    assert!(
        home_hits.load(Ordering::SeqCst) >= 2,
        "expected slot-busy waits/retries on home node"
    );
    assert_eq!(
        other_hits.load(Ordering::SeqCst),
        0,
        "keep_session_home must NEVER switch to backup node"
    );

    // B) The wrap kernel's own no-capacity envelope is `KernelBusy` too, so it follows the same
    //    home policy as `runtime_queue_full`: waits on `anth-home`, never touches `anth-other`,
    //    and ends with the home-busy 429 instead of the kernel's body. (Before C: a 5xx bans
    //    `anth-home` for 30s, which would send the next turn to `anth-other`.)
    home_hits.store(0, Ordering::SeqCst);
    home_status_mode.store(KERNEL_NO_CAPACITY_MODE, Ordering::SeqCst);
    let out_kernel = runner.execute_unified(mk_ctx("req-kernel")).await.unwrap();
    match out_kernel {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status.as_u16(), 429);
            assert_eq!(
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("1")
            );
            let body = String::from_utf8_lossy(&resp.body);
            assert!(!body.contains("no compatible capacity"), "{body}");
            let v: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(v["error"]["code"], "pool_overloaded");
            assert_eq!(v["error"]["details"]["reason"], "session_home_slot_busy");
        }
        other => panic!("expected Immediate 429, got {other:?}"),
    }
    assert!(
        home_hits.load(Ordering::SeqCst) >= 2,
        "expected kernel no-capacity waits/retries on home node"
    );
    assert_eq!(
        other_hits.load(Ordering::SeqCst),
        0,
        "keep_session_home must NEVER switch to backup node"
    );

    // B2) The same envelope marked `x-should-failover: false` is not retried, and the client
    //     still gets the pool-busy 429 with a Retry-After, never the kernel's body.
    home_hits.store(0, Ordering::SeqCst);
    home_status_mode.store(KERNEL_NO_FAILOVER_MODE, Ordering::SeqCst);
    let out_no_failover = runner
        .execute_unified(mk_ctx("req-kernel-no-failover"))
        .await
        .unwrap();
    match out_no_failover {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status.as_u16(), 429);
            assert_eq!(
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("5")
            );
            let body = String::from_utf8_lossy(&resp.body);
            assert!(!body.contains("no compatible capacity"), "{body}");
            assert!(!body.contains("worker_error"), "{body}");
            let v: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(v["error"]["code"], "pool_overloaded");
        }
        other => panic!("expected Immediate 429, got {other:?}"),
    }
    assert_eq!(home_hits.load(Ordering::SeqCst), 1);
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);

    // B3) With the default wait (`home_slot_busy_max_wait_ms = 0`: wait until the deadline), a
    //     wait that uses up the whole budget ends as the home-busy 429. It must not dispatch
    //     once more into an expired deadline: that times out and charges the home node a
    //     timeout failure for a slot that is merely busy.
    let fleet_short = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": {
                "keep_session_home": true,
                "total_retry_deadline_ms": 400,
                "max_account_switches": 3
            }
        }),
        endpoints: vec![
            make_qa_endpoint("anth-home", &home_url, "anthropic", true),
            make_qa_endpoint("anth-other", &other_url, "anthropic", true),
        ],
    });
    let runner_short = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet_short.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet_short,
            Arc::new(QaStubLicense2),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    home_hits.store(0, Ordering::SeqCst);
    home_status_mode.store(KERNEL_NO_CAPACITY_MODE, Ordering::SeqCst);
    let out_deadline = runner_short
        .execute_unified(mk_ctx("req-kernel-deadline"))
        .await
        .unwrap();
    match out_deadline {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status.as_u16(), 429);
            let v: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(v["error"]["details"]["reason"], "session_home_slot_busy");
        }
        other => panic!("expected Immediate 429, got {other:?}"),
    }
    assert_eq!(
        home_hits.load(Ordering::SeqCst),
        1,
        "no dispatch into an expired deadline"
    );
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);
    let (home_ban_until_ms, _, _) = engine.transient_ban_snapshot("api_endpoint:anth-home");
    assert!(
        home_ban_until_ms <= engine.now_ms(),
        "a busy home slot must not be banned by the wait"
    );

    // C) Continuing turn with non-slot-busy `500` retries `anth-home` once (`max_same_account_retries = 1`)
    //    and stops with home node's error without touching `anth-other`.
    home_hits.store(0, Ordering::SeqCst);
    home_status_mode.store(500, Ordering::SeqCst);
    // A genuine FIFO wait must be charged once, even when the same lease is retried.
    let gate_key = scheduler_proto::ScopedSessionKey::for_api_key(
        "__virtual_claude__",
        ModelFamily::Claude,
        "ak-home",
        &scheduler_session,
    );
    let gate = engine.session_gates.try_acquire(&gate_key).unwrap();
    let release_gate = async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(gate);
    };
    let (out_500, _) = tokio::join!(runner.execute_unified(mk_ctx("req-500")), release_gate);
    let out_500 = out_500.unwrap();
    let rows: Vec<_> = attempts
        .take_attempt_rows()
        .into_iter()
        .filter(|row| row.request_id == "req-500")
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].queue_wait_ms.unwrap_or(0) >= 20);
    assert_eq!(
        rows[0].wait_ms,
        scheduler_wait_ms(rows[0].queue_wait_ms, rows[0].scheduling_ms)
    );
    assert_eq!(
        rows[1].queue_wait_ms,
        Some(0),
        "same-lease retry must not double-count FIFO wait"
    );
    assert_eq!(rows[1].scheduling_ms, Some(0));
    assert_eq!(rows[1].wait_ms, Some(0));
    match out_500 {
        UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status.as_u16(), 500),
        other => panic!("expected Immediate 500, got {other:?}"),
    }
    assert_eq!(home_hits.load(Ordering::SeqCst), 2);
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);

    home_srv.abort();
    other_srv.abort();
}

pub(super) async fn execute_unified_kernel_no_capacity_switches_without_ban_and_ends_desensitized()
{
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

    // The wrap kernel's refusal when every process slot of the slot is taken, as captured from
    // a production slot.
    const KERNEL_BODY: &str = r#"{"ok":false,"error":{"type":"worker_error","code":"no_capacity","message":"no compatible capacity is currently available","status":503}}"#;
    // What a node answers next: 200, the kernel envelope (503), or a plain upstream 500.
    const KERNEL: u16 = 503;
    const PLAIN_500: u16 = 500;

    let spawn = |mode: Arc<AtomicU16>, hits: Arc<AtomicUsize>| async move {
        spawn_qa_mock_server(move |_req| {
            hits.fetch_add(1, Ordering::SeqCst);
            let mode = mode.load(Ordering::SeqCst);
            async move {
                let (status, body) = if mode == KERNEL {
                    (503, KERNEL_BODY)
                } else if mode == PLAIN_500 {
                    (
                        500,
                        r#"{"type":"error","error":{"type":"api_error","message":"upstream boom"}}"#,
                    )
                } else {
                    (
                        200,
                        r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#,
                    )
                };
                http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(body)))
                    .unwrap()
            }
        })
        .await
    };

    let home_hits = Arc::new(AtomicUsize::new(0));
    let other_hits = Arc::new(AtomicUsize::new(0));
    let home_mode = Arc::new(AtomicU16::new(200));
    let other_mode = Arc::new(AtomicU16::new(200));
    let (home_url, home_srv) = spawn(Arc::clone(&home_mode), Arc::clone(&home_hits)).await;
    let (other_url, other_srv) = spawn(Arc::clone(&other_mode), Arc::clone(&other_hits)).await;

    struct QaStubLicense3;
    impl gateway_risk::CragLicenseVerifier for QaStubLicense3 {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-kernel-cap"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: ["anth-home", "anth-other"]
                .into_iter()
                .map(|id| BackendNodeConfig {
                    node_key: NodeKey::from(format!("api_endpoint:{id}")),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::from(id),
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
                        max_concurrency: 2,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                })
                .collect(),
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: ["anth-home", "anth-other"]
                    .into_iter()
                    .enumerate()
                    .map(|(i, id)| PoolMemberConfig {
                        node_key: NodeKey::from(format!("api_endpoint:{id}")),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::from(id),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: (i + 1) as i32,
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    // `keep_session_home` stays off: the ordinary path for a busy slot.
    let fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": {
                "max_account_switches": 3,
                "max_same_account_retries": 3,
                "same_account_retry_delay_ms": 1
            }
        }),
        endpoints: vec![
            make_qa_endpoint("anth-home", &home_url, "anthropic", true),
            make_qa_endpoint("anth-other", &other_url, "anthropic", true),
        ],
    });
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet,
            Arc::new(QaStubLicense3),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let mk_ctx = |req_id: &str| UnifiedRequestContext {
        request_id: CompactString::from(req_id),
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        headers: HeaderMap::new(),
        raw_body: Bytes::from(
            r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":16,"messages":[{"role":"user","content":"Inspect kernel capacity."},{"role":"assistant","content":"Inspecting."},{"role":"user","content":"Continue."}],"metadata":{"user_id":"sess-kernel-cap-1"}}"#,
        ),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("ak-kernel"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "api" })),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
            ..Default::default()
        },
        client_ip: None,
        device_id: None,
    };
    let banned = |id: &str| {
        let (until_ms, _, _) = engine.transient_ban_snapshot(&format!("api_endpoint:{id}"));
        until_ms > engine.now_ms()
    };

    // 1) First turn commits on `anth-home`.
    let prime = runner
        .execute_unified(mk_ctx("req-kc-prime"))
        .await
        .unwrap();
    match prime {
        UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status.as_u16(), 200),
        other => panic!("expected 200 prime, got {other:?}"),
    }
    assert_eq!(home_hits.load(Ordering::SeqCst), 1);
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);

    // 2) The kernel's own no-capacity 503 on `anth-home`: no same-account retry on a slot that
    //    has no room, no ban, straight to `anth-other`.
    home_mode.store(KERNEL, Ordering::SeqCst);
    let switched = runner
        .execute_unified(mk_ctx("req-kc-switch"))
        .await
        .unwrap();
    match switched {
        UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status.as_u16(), 200),
        other => panic!("expected Immediate 200 from the other node, got {other:?}"),
    }
    assert_eq!(
        home_hits.load(Ordering::SeqCst),
        2,
        "a full slot must not burn same-account retries"
    );
    assert_eq!(other_hits.load(Ordering::SeqCst), 1);
    assert!(
        !banned("anth-home"),
        "kernel no-capacity must not ban the node"
    );
    assert_eq!(
        engine.node_health_snapshot("api_endpoint:anth-home").3,
        0,
        "kernel no-capacity must not count as a node failure"
    );

    // 3) No other node has room either: the client gets the pool-busy 429 with a
    //    Retry-After, never the kernel's body, and still no ban.
    other_mode.store(KERNEL, Ordering::SeqCst);
    let exhausted = runner
        .execute_unified(mk_ctx("req-kc-exhausted"))
        .await
        .unwrap();
    match exhausted {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status.as_u16(), 429);
            assert_eq!(
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("5")
            );
            let body = String::from_utf8_lossy(&resp.body);
            assert!(!body.contains("no compatible capacity"), "{body}");
            assert!(!body.contains("worker_error"), "{body}");
            let v: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(v["error"]["code"], "pool_overloaded");
        }
        other => panic!("expected Immediate 429, got {other:?}"),
    }
    assert!(!banned("anth-home"));
    assert!(!banned("anth-other"));

    // 4) Contrast: a plain upstream 500 does count as a node failure and bans the node it hit.
    //    A runner that may not switch, so the request fails on one node only (a request that
    //    fails with the same 5xx on two nodes is rolled back as poisoned, bans included).
    let fleet_no_switch = Arc::new(QaTestFleetStore {
        routing: json!({ "failover": { "max_account_switches": 0 } }),
        endpoints: vec![
            make_qa_endpoint("anth-home", &home_url, "anthropic", true),
            make_qa_endpoint("anth-other", &other_url, "anthropic", true),
        ],
    });
    let runner_no_switch = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet_no_switch.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet_no_switch,
            Arc::new(QaStubLicense3),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    home_mode.store(PLAIN_500, Ordering::SeqCst);
    other_mode.store(PLAIN_500, Ordering::SeqCst);
    let home_before = home_hits.load(Ordering::SeqCst);
    let other_before = other_hits.load(Ordering::SeqCst);
    let plain = runner_no_switch
        .execute_unified(mk_ctx("req-kc-plain500"))
        .await
        .unwrap();
    match plain {
        UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status.as_u16(), 500),
        other => panic!("expected Immediate 500, got {other:?}"),
    }
    let home_hit = home_hits.load(Ordering::SeqCst) > home_before;
    let other_hit = other_hits.load(Ordering::SeqCst) > other_before;
    assert!(home_hit ^ other_hit, "expected exactly one attempt");
    assert_eq!(
        banned("anth-home"),
        home_hit,
        "an upstream 5xx bans the node it hit"
    );
    assert_eq!(
        banned("anth-other"),
        other_hit,
        "an upstream 5xx bans the node it hit"
    );

    home_srv.abort();
    other_srv.abort();
}

pub(super) fn kernel_no_capacity_terminal_is_desensitized() {
    // What the plain-HTTP path builds for the wrap kernel's local capacity refusal.
    let pending = |code: &str| PendingAttemptFailure {
        scheduler_signature: None,
        canonical: CanonicalStreamError {
            code: CompactString::from(code),
            message: "no compatible capacity is currently available".to_owned(),
            status: 503,
            retryable: true,
            is_context_length_exceeded: false,
        },
        error_class: ErrorClass::KernelBusy,
        retry_after_sec: None,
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
    let code_of = |rendered: &RenderedClientResponse| {
        let body: Value = serde_json::from_slice(&rendered.body).expect("json body");
        body["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };

    // Every candidate answered with the kernel's local capacity refusal: the client gets the
    // pool wording and a Retry-After, not the kernel's text.
    let rendered = render_pending_terminal_response(
        WireProtocol::Anthropic,
        &pending("kernel_no_capacity"),
        false,
        false,
    );
    assert_eq!(rendered.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(code_of(&rendered), "pool_overloaded");
    assert_eq!(
        rendered
            .headers
            .get(http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("5")
    );
    assert!(!String::from_utf8_lossy(&rendered.body).contains("no compatible capacity"));

    // Panel diagnostics keep the kernel's own wording.
    let diagnostics = render_pending_terminal_response(
        WireProtocol::Anthropic,
        &pending("kernel_no_capacity"),
        true,
        false,
    );
    assert_eq!(code_of(&diagnostics), "kernel_no_capacity");
    assert!(diagnostics.headers.get(http::header::RETRY_AFTER).is_none());

    // The sibling runtime-queue reason is untouched.
    let queue = render_pending_terminal_response(
        WireProtocol::Anthropic,
        &pending("runtime_queue_full"),
        false,
        false,
    );
    assert_eq!(code_of(&queue), "runtime_queue_full");
    assert!(queue.headers.get(http::header::RETRY_AFTER).is_none());
}

pub(super) fn account_side_failures_switch_accounts_and_hide_upstream_text() {
    let mk = |status: u16, code: &str, message: &str| CanonicalStreamError {
        code: CompactString::from(code),
        message: message.to_owned(),
        status,
        retryable: false,
        is_context_length_exceeded: false,
    };
    // A pre-first-frame SSE auth error arrives non-retryable; it is about the account.
    let revoked = PendingAttemptFailure::from_canonical(
        mk(
            401,
            "authentication_error",
            "OAuth access token has been revoked.",
        ),
        None,
        false,
    );
    assert!(revoked.canonical.retryable);
    let shown = revoked.client_canonical();
    assert_eq!(shown.status, 429);
    assert_eq!(shown.code.as_str(), "pool_overloaded");
    assert_eq!(shown.message, CLIENT_POOL_BUSY_MESSAGE);
    // The raw text is still what failure reports carry.
    assert!(revoked.canonical.message.contains("revoked"));

    let limited = PendingAttemptFailure::from_canonical(
        mk(
            429,
            "rate_limit_error",
            "This request would exceed your account's rate limit. Please try again later.",
        ),
        None,
        false,
    );
    assert!(limited.canonical.retryable);
    let shown = limited.client_canonical();
    assert_eq!(shown.status, 429);
    assert_eq!(shown.message, CLIENT_POOL_BUSY_MESSAGE);

    let gemini_verify = PendingAttemptFailure::from_gemini_canonical(
        mk(403, "permission_denied", "Verify your account to continue."),
        None,
        None,
    );
    assert_eq!(gemini_verify.client_canonical().status, 429);
    assert!(!gemini_verify.client_canonical().message.contains("Verify"));

    let escaped_raw = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Verify your account to continue.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED","metadata":{"validationUrl":"https://accounts.google.com/signin/continue?sarp=1\u0026scc=1\u0026continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini\u0026plt=AKgnsbt7_xyz"}}]}}"#;
    let expected_url = "https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_xyz";
    let gemini_sse_verify = PendingAttemptFailure::from_gemini_canonical(
        mk(403, "PERMISSION_DENIED", "Verify your account to continue."),
        None,
        Some(escaped_raw),
    );
    assert_eq!(gemini_sse_verify.action_url.as_deref(), Some(expected_url));
    let pinned_diag =
        render_pending_terminal_response(WireProtocol::Gemini, &gemini_sse_verify, true, true);
    assert_eq!(pinned_diag.status, StatusCode::FORBIDDEN);
    let pinned_json: serde_json::Value = serde_json::from_slice(&pinned_diag.body).unwrap();
    assert_eq!(
        pinned_json["error"]["details"][0]["reason"],
        "gemini_account_verification_required"
    );
    assert_eq!(
        pinned_json["error"]["details"][0]["metadata"]["upstream_reason"],
        "VALIDATION_REQUIRED"
    );
    assert_eq!(
        pinned_json["error"]["details"][0]["metadata"]["validation_url"],
        expected_url
    );

    let license = PendingAttemptFailure {
        canonical: mk(403, "crag_license_denied", "license_invalid"),
        ..PendingAttemptFailure::from_canonical(mk(403, "x", "y"), None, false)
    };
    assert_eq!(license.client_canonical().status, 429);

    // Request-side failures pass through untouched.
    let bad_request = PendingAttemptFailure::from_canonical(
        mk(400, "invalid_request_error", "messages: field required"),
        None,
        false,
    );
    assert!(!bad_request.canonical.retryable);
    assert_eq!(
        bad_request.client_canonical().message,
        "messages: field required"
    );
    let overloaded = PendingAttemptFailure::from_canonical(
        mk(529, "overloaded_error", "Overloaded"),
        None,
        false,
    );
    assert_eq!(overloaded.client_canonical().message, "Overloaded");

    // An explicit content-policy refusal judges the prompt, not the account: even when it arrives as a
    // 403 `permission_error` (status-only `AuthError`), it must not fail over to other accounts and the
    // client keeps seeing the refusal text.
    let policy_refusal = PendingAttemptFailure::from_canonical(
        mk(
            403,
            "permission_error",
            "Output blocked by content filtering policy (Usage Policy)",
        ),
        None,
        false,
    );
    assert!(!policy_refusal.canonical.retryable);
    assert_eq!(policy_refusal.client_canonical().status, 403);
    assert!(
        policy_refusal
            .client_canonical()
            .message
            .contains("content filtering policy")
    );
    // Only the policy wording protects it: the same 403 code without it is still account-side.
    let plain_403 = PendingAttemptFailure::from_canonical(
        mk(
            403,
            "permission_error",
            "Your account is not allowed to use this model.",
        ),
        None,
        false,
    );
    assert!(plain_403.canonical.retryable);
    assert_eq!(plain_403.client_canonical().status, 429);
    // A disabled organization is an account fault too.
    let disabled_org = PendingAttemptFailure::from_canonical(
        mk(
            403,
            "permission_error",
            "This organization has been disabled.",
        ),
        None,
        false,
    );
    assert!(disabled_org.canonical.retryable);
    assert_eq!(disabled_org.client_canonical().status, 429);
    // A 400 that the refusal classifier labels (billing, not policy) is account-side as well: only a
    // policy verdict opts out, not any verdict.
    let no_credit = PendingAttemptFailure::from_canonical(
        mk(
            400,
            "invalid_request_error",
            "Your credit balance is too low to access the Anthropic API.",
        ),
        None,
        false,
    );
    assert!(no_credit.canonical.retryable);
    assert_eq!(no_credit.client_canonical().status, 429);
}

pub(super) async fn session_home_node_gives_up_the_home_on_every_account_side_failure() {
    async fn home_action(
        pending: PendingAttemptFailure,
        cfg: &FailoverConfig,
    ) -> UnifiedAttemptFailureAction {
        let mut retries = 0usize;
        let mut lease = None;
        let now = Instant::now();
        resolve_unified_pre_commit_failure_inner(
            &pending,
            true,
            false,
            false,
            false,
            0,
            1,
            1,
            4,
            1,
            4,
            true,
            0,
            now,
            now + Duration::from_secs(30),
            cfg,
            &mut retries,
            &mut lease,
            None,
            WireProtocol::Anthropic,
        )
        .await
    }
    let mk = |status: u16, code: &str, message: &str| CanonicalStreamError {
        code: CompactString::from(code),
        message: message.to_owned(),
        status,
        retryable: false,
        is_context_length_exceeded: false,
    };
    let cfg = FailoverConfig::default();
    // A rate-limited or revoked home account is left for another one, like a banned one.
    for (status, code, message) in [
        (
            429,
            "rate_limit_error",
            "This request would exceed your rate limit.",
        ),
        (
            401,
            "authentication_error",
            "OAuth access token has been revoked.",
        ),
    ] {
        let pending = PendingAttemptFailure::from_canonical(mk(status, code, message), None, false);
        assert!(
            matches!(
                home_action(pending, &cfg).await,
                UnifiedAttemptFailureAction::SwitchToNextNode
            ),
            "{status} on the home node must switch accounts"
        );
    }
    // A request-side 400 is returned to the client as is.
    let bad_request = PendingAttemptFailure::from_canonical(
        mk(400, "invalid_request_error", "messages: field required"),
        None,
        false,
    );
    assert!(matches!(
        home_action(bad_request, &cfg).await,
        UnifiedAttemptFailureAction::ReturnImmediate(_)
    ));
}

pub(super) async fn codex_account_model_unsupported_400_switches_nodes_and_keeps_the_original_400()
{
    async fn action(
        pending: &PendingAttemptFailure,
        is_home_node: bool,
        distinct_nodes_count: usize,
        prior_account_model_unsupported_nodes: usize,
    ) -> UnifiedAttemptFailureAction {
        let mut retries = 0usize;
        let mut lease = None;
        let now = Instant::now();
        resolve_unified_pre_commit_failure_inner(
            pending,
            is_home_node,
            false,
            false,
            false,
            0,
            1,
            1,
            4,
            distinct_nodes_count,
            4,
            true,
            prior_account_model_unsupported_nodes,
            now,
            now + Duration::from_secs(30),
            &FailoverConfig::default(),
            &mut retries,
            &mut lease,
            None,
            WireProtocol::Anthropic,
        )
        .await
    }
    let mk = |status: u16, code: &str, message: &str| CanonicalStreamError {
        code: CompactString::from(code),
        message: message.to_owned(),
        status,
        retryable: false,
        is_context_length_exceeded: false,
    };
    let codex = |canonical: CanonicalStreamError| {
        PendingAttemptFailure::from_canonical(canonical, None, false)
            .with_codex_account_model_unsupported(TargetChannel::CodexOAuth)
    };
    const WORDING: &str = "not supported when using Codex with a ChatGPT account";

    // Wire shape 1: the upstream JSON error, reduced to `error.message`.
    let plain = codex(mk(
        400,
        "model_not_found",
        "The 'gpt-5.6-sol' model is not supported when using Codex with a ChatGPT account.",
    ));
    // Wire shape 2: the same condition wrapped by the slot kernel.
    let wrapped = codex(mk(
        400,
        "upstream_400",
        "upstream status 400: {\"detail\":\"The 'gpt-6.2-sol' model is not supported when using Codex with a ChatGPT account.\",\"error\":{\"type\":\"invalid_request_error\"}}",
    ));

    for pending in [&plain, &wrapped] {
        assert!(pending.canonical.retryable);
        // The account is alive: the class stays `Client4xx`, never auth-dead or banned.
        assert_eq!(pending.error_class, ErrorClass::Client4xx);
        assert!(!pending.auth_dead);
        assert_eq!(
            pending.scheduler_signature.as_deref(),
            Some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE)
        );
        // The scheduler sees the upstream message and the distinct signature.
        let report = pending.to_failure_report(None);
        assert_eq!(report.http_status, 400);
        assert_eq!(report.error_class, ErrorClass::Client4xx);
        assert_eq!(
            report.error_signature.as_deref(),
            Some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE)
        );
        assert!(
            report
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains(WORDING))
        );
        // A sticky home node and a plain failover both switch to another node.
        assert!(matches!(
            action(pending, true, 1, 0).await,
            UnifiedAttemptFailureAction::SwitchToNextNode
        ));
        assert!(matches!(
            action(pending, false, 1, 0).await,
            UnifiedAttemptFailureAction::SwitchToNextNode
        ));
        // No other node can serve the request: the client still gets the original 400.
        let UnifiedAttemptFailureAction::ReturnImmediate(rendered) =
            action(pending, false, 4, 0).await
        else {
            panic!("node cap reached must return the upstream error");
        };
        assert_eq!(rendered.status, http::StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&rendered.body).expect("json body");
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(WORDING))
        );
        // A second distinct account answered the same wording: the model is missing pool-wide
        // (retired or bare id), so stop the failover even with switch budget left and hand the
        // client its 400 instead of re-uploading the prompt to every remaining slot.
        let UnifiedAttemptFailureAction::ReturnImmediate(rendered) =
            action(pending, false, 1, 1).await
        else {
            panic!("second distinct unsupported account must stop the fan-out");
        };
        assert_eq!(rendered.status, http::StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&rendered.body).expect("json body");
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(WORDING))
        );
        // Home node, second distinct hit: same stop rule.
        assert!(matches!(
            action(pending, true, 1, 1).await,
            UnifiedAttemptFailureAction::ReturnImmediate(_)
        ));
    }

    // The match ignores case.
    let upper = codex(mk(
        400,
        "model_not_found",
        "The 'gpt-5.6-sol' model IS NOT SUPPORTED WHEN USING CODEX WITH A CHATGPT ACCOUNT.",
    ));
    assert!(upper.canonical.retryable);

    // A generic 400 stays request-scoped and non-retryable.
    let generic = codex(mk(400, "invalid_request_error", "messages: field required"));
    assert!(!generic.canonical.retryable);
    assert_eq!(generic.scheduler_signature, None);
    assert!(matches!(
        action(&generic, false, 1, 0).await,
        UnifiedAttemptFailureAction::ReturnImmediate(_)
    ));

    // The wording is Codex-specific: the same text on a Claude channel stays request-scoped.
    let claude = PendingAttemptFailure::from_canonical(
        mk(
            400,
            "invalid_request_error",
            "The 'gpt-5.6-sol' model is not supported when using Codex with a ChatGPT account.",
        ),
        None,
        false,
    )
    .with_codex_account_model_unsupported(TargetChannel::CcNativeCrag);
    assert!(!claude.canonical.retryable);
    assert_eq!(claude.scheduler_signature, None);
}

pub(super) async fn native_anthropic_pre_commit_sse_classifies_timeout_and_unknown_error() {
    use scheduler_core::health::{FIRST_BYTE_TIMEOUT_SIGNATURE, is_first_byte_timeout};

    let first_output = "request timed out: first_output";
    for (code, message, status, retryable, scheduler_signature) in [
        (
            "timeout_error",
            first_output,
            504,
            true,
            FIRST_BYTE_TIMEOUT_SIGNATURE,
        ),
        (
            "timeout_error",
            "request timed out: idle",
            504,
            true,
            "timeout_error",
        ),
        (
            "timeout_error",
            "request timed out: first_output ",
            504,
            true,
            "timeout_error",
        ),
        (
            "unrecognized_error",
            first_output,
            502,
            false,
            "unrecognized_error",
        ),
    ] {
        let payload = json!({"type":"error","error":{"type":code,"message":message}});
        let sse = Bytes::from(format!("event: error\ndata: {payload}\n\n"));
        let mut stream = UnifiedRawStream::ApiDirect(
            crate::api_direct::ApiDirectBodyStream::from_bytes(sse.clone()),
        );
        let mut decoder = AnyUpstreamDecoder::Anthropic(ClaudeUpstreamEventDecoder::new());
        let err = hold_until_first_stream_commit(
            &mut AttemptDiagnostics::default(),
            &mut stream,
            &mut decoder,
            true,
            "claude-sonnet-4-6",
            Instant::now() + Duration::from_secs(1),
        )
        .await
        .expect_err("native error frame must fail before commit");
        assert_eq!((err.status, err.retryable), (status, retryable), "{code}");
        assert_eq!(err.code.as_str(), code);
        assert_eq!(err.message, message);

        let pending = PendingAttemptFailure::from_canonical(err, None, true);
        for (channel, is_sse) in [
            (TargetChannel::CcNativeCrag, false),
            (TargetChannel::ApiDirect(WireProtocol::Anthropic), true),
        ] {
            let report = pending
                .clone()
                .with_sse_timeout_signature(channel, is_sse)
                .to_failure_report(None);
            assert_eq!(report.error_signature.as_deref(), Some(code));
        }
        let check_report = |pending: PendingAttemptFailure| {
            let pending = pending.with_sse_timeout_signature(TargetChannel::CcNativeCrag, true);
            let report = pending.to_failure_report(None);
            assert_eq!(report.error_signature.as_deref(), Some(scheduler_signature));
            assert_eq!(
                is_first_byte_timeout(&report),
                scheduler_signature == FIRST_BYTE_TIMEOUT_SIGNATURE
            );
            let response =
                render_pending_terminal_response(WireProtocol::Anthropic, &pending, false, false);
            let body: Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(response.status.as_u16(), status);
            assert_eq!(body["error"]["code"], code);
            assert_eq!(body["error"]["message"], message);
        };
        check_report(pending);

        if code == "timeout_error" {
            let (tx, _rx) = mpsc::channel(8);
            let mut proc = SseStreamProcessor::with_config(
                SseMode::Realtime,
                SseTransformPlan::RawFastPath,
                SseProcessorConfig {
                    defer_pre_commit_frames: true,
                    ..Default::default()
                },
                tx,
            );
            proc.push_chunk(&sse).await.unwrap();
            let error = proc
                .take_pre_commit_error()
                .expect("raw SSE error before commit");
            assert_eq!(error.status, status);
            check_report(pending_from_pre_commit_sse_error(error, None));
        }
    }
}

pub(super) fn from_canonical_keeps_kernel_busy_timeout_and_context_classes_for_pre_commit_exits() {
    let mk = |status: u16, code: &str, message: &str, ctx: bool| CanonicalStreamError {
        code: CompactString::from(code),
        message: message.to_owned(),
        status,
        retryable: status >= 500 || status == 429 || status == 408,
        is_context_length_exceeded: ctx,
    };
    let class_of = |status: u16, code: &str, message: &str, ctx: bool| {
        PendingAttemptFailure::from_canonical(mk(status, code, message, ctx), None, true)
            .error_class
    };

    // The kernel's own queue saturation is not a node fault, whatever status the decoder gave it.
    assert_eq!(
        class_of(503, "api_error", "CRAG runtime queue is full", false),
        ErrorClass::KernelBusy
    );
    assert_eq!(
        class_of(502, "runtime_queue_full", "busy", false),
        ErrorClass::KernelBusy
    );
    // A 503 without that text is still an ordinary upstream failure.
    assert_eq!(
        class_of(503, "api_error", "backend unavailable", false),
        ErrorClass::Server5xx
    );
    // The text match ignores case, like `classify_upstream_http_response`.
    assert_eq!(
        class_of(503, "api_error", "CRAG Runtime Queue Is Full", false),
        ErrorClass::KernelBusy
    );
    // `408 | 504` is decided first, as on the HTTP path: a gateway timeout that happens to
    // mention a full queue is still a timeout, not kernel saturation.
    assert_eq!(
        class_of(504, "api_error", "upstream runtime queue is full", false),
        ErrorClass::Timeout
    );

    // 408 / 504 are timeouts (same mapping as `classify_upstream_http_response`).
    assert_eq!(
        class_of(504, "timeout_error", "deadline", false),
        ErrorClass::Timeout
    );
    assert_eq!(
        class_of(408, "api_error", "request timed out", false),
        ErrorClass::Timeout
    );
    assert_eq!(
        class_of(502, "api_error", "bad gateway", false),
        ErrorClass::Server5xx
    );

    // An upstream overload arriving in-stream sorts like the HTTP 5xx overload body
    // (`classify_upstream_http_response` -> `Overloaded529`), not as a generic 5xx.
    assert_eq!(
        class_of(502, "server_is_overloaded", "busy", false),
        ErrorClass::Overloaded529
    );
    assert_eq!(
        class_of(
            502,
            "api_error",
            "The server is overloaded or not ready yet.",
            false
        ),
        ErrorClass::Overloaded529
    );
    assert_eq!(
        class_of(503, "overloaded_error", "Overloaded", false),
        ErrorClass::Overloaded529
    );
    // Only 5xx carries that meaning in-stream, as on the HTTP path: a 4xx that merely
    // mentions overload stays a client error, and a queue-full 503 stays kernel saturation.
    assert_eq!(
        class_of(400, "api_error", "model overloaded", false),
        ErrorClass::Client4xx
    );
    assert_eq!(
        class_of(
            503,
            "api_error",
            "runtime queue is full (overloaded)",
            false
        ),
        ErrorClass::KernelBusy
    );

    // A prompt-too-long failure is the request's fault and must not penalise the node.
    assert_eq!(
        class_of(400, "invalid_request_error", "bad input", true),
        ErrorClass::ContextTooLong
    );
    assert_eq!(
        class_of(
            400,
            "invalid_request_error",
            "prompt is too long: 250000 tokens",
            false
        ),
        ErrorClass::ContextTooLong
    );
    assert_eq!(
        class_of(400, "invalid_request_error", "invalid temperature", false),
        ErrorClass::Client4xx
    );

    // Existing mappings are unchanged.
    assert_eq!(
        class_of(529, "overloaded_error", "overloaded", false),
        ErrorClass::Overloaded529
    );
    assert_eq!(
        class_of(429, "rate_limit_error", "slow down", false),
        ErrorClass::RateLimit429
    );
    assert_eq!(
        class_of(
            429,
            "rate_limit_error",
            "Individual quota reached. Resets in 2m0s.",
            false
        ),
        ErrorClass::QuotaExhausted
    );
    assert_eq!(
        class_of(401, "authentication_error", "bad key", false),
        ErrorClass::AuthError
    );
    assert_eq!(
        class_of(
            403,
            "permission_error",
            "Account disabled for TOS_VIOLATION",
            false
        ),
        ErrorClass::PermanentBan
    );
    assert_eq!(
        class_of(404, "not_found_error", "nope", false),
        ErrorClass::Client4xx
    );

    // Single-model Codex capacity error (`turn_rate_limit_exceeded` / `"Codex is at capacity"`)
    // classifies as model-scoped RateLimit429 and refuses frame-observation upgrade to
    // account-wide QuotaExhausted.
    let single_model_cap = PendingAttemptFailure::from_canonical(
        CanonicalStreamError {
            code: CompactString::const_new("turn_rate_limit_exceeded"),
            message: "Codex is at capacity, please try again later".to_owned(),
            status: 429,
            retryable: true,
            is_context_length_exceeded: false,
        },
        None,
        true,
    );
    assert_eq!(single_model_cap.error_class, ErrorClass::RateLimit429);
    assert_eq!(
        single_model_cap.scheduler_signature.as_deref(),
        Some(scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE)
    );
    assert!(!single_model_cap.retry_same_account);
    assert_eq!(single_model_cap.quota_exhausted_confirmed, Some(false));

    let rejected_5h_obs = crate::codex_rate_limits::FrameQuotaObservation {
        quota: Some(scheduler_proto::QuotaHeaders {
            rejected_5h: true,
            resets_at_ms: Some(1_700_018_000_000),
            ..Default::default()
        }),
        retry_after_sec: Some(18_000),
    };
    let after_obs = single_model_cap.with_frame_observation(Some(&rejected_5h_obs), None);
    assert_eq!(after_obs.error_class, ErrorClass::RateLimit429);
    assert_eq!(after_obs.retry_after_sec, None);

    // Control: a non-model-capacity 429 still upgrades to account-wide QuotaExhausted on rejected_5h.
    let generic_429 = PendingAttemptFailure::from_canonical(
        CanonicalStreamError {
            code: CompactString::const_new("rate_limit_exceeded"),
            message: "Too many requests".to_owned(),
            status: 429,
            retryable: true,
            is_context_length_exceeded: false,
        },
        None,
        true,
    )
    .with_frame_observation(Some(&rejected_5h_obs), None);
    assert_eq!(generic_429.error_class, ErrorClass::QuotaExhausted);
    assert_eq!(generic_429.retry_after_sec, Some(18_000));
}

/// R4/R5: a ban-triggered switch is queued for `slot_switch_enqueue_buffer_ms` and the new slot
/// only receives the request after the full slot-switch sanitize (foreign reasoning blob and
/// stale turn state stripped, session headers re-synced).
pub(super) async fn switch_queue_dispatch_only_after_full_sanitize() {
    use http_body_util::BodyExt;
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BUFFER_MS: u64 = 120;

    struct VmFleetStore {
        routing: Value,
        vms: Vec<gateway_store::VmRuntimeRecord>,
    }
    impl FleetSnapshotStore for VmFleetStore {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: self.routing.clone(),
                ..Default::default()
            })
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .iter()
                .find(|v| v.vm_id.as_str() == vm_id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms.iter().cloned().map(Arc::new).collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            Vec::new()
        }
        fn read_token_cached(
            &self,
            path: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Err(gateway_store::StoreError::NotFound(
                path.display().to_string(),
            ))
        }
    }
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

    type Captured = Arc<Mutex<Vec<(Instant, BTreeMap<String, String>, String)>>>;
    let a_hits = Arc::new(AtomicUsize::new(0));
    let a_failed_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let b_captured: Captured = Arc::new(Mutex::new(Vec::new()));

    let a_hits_srv = Arc::clone(&a_hits);
    let a_failed_srv = Arc::clone(&a_failed_at);
    let (url_a, srv_a) = spawn_qa_mock_server(move |req| {
        let hits = Arc::clone(&a_hits_srv);
        let failed_at = Arc::clone(&a_failed_srv);
        async move {
            let _ = req.into_body().collect().await;
            if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                let sse = concat!(
                    "event: response.output_item.done\n",
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"rs_a_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"plan a\"}],\"encrypted_content\":\"enc_owner_a_sq_1\"}}\n\n",
                    "event: response.output_item.done\n",
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"msg_a_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"A_OK\"}]}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_a_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                );
                http::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(http_body_util::Full::new(Bytes::from(sse)))
                    .unwrap()
            } else {
                *failed_at.lock().unwrap() = Some(Instant::now());
                http::Response::builder()
                    .status(503)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"error":{"type":"server_error","message":"upstream unavailable"}}"#,
                    )))
                    .unwrap()
            }
        }
    })
    .await;

    let b_cap_srv = Arc::clone(&b_captured);
    let (url_b, srv_b) = spawn_qa_mock_server(move |req| {
        let cap = Arc::clone(&b_cap_srv);
        async move {
            let arrived = Instant::now();
            let mut hdrs_map = BTreeMap::new();
            for (k, v) in req.headers() {
                if let Ok(vs) = v.to_str() {
                    hdrs_map.insert(k.as_str().to_ascii_lowercase(), vs.to_owned());
                }
            }
            let body_bytes = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            cap.lock().unwrap().push((
                arrived,
                hdrs_map,
                String::from_utf8_lossy(&body_bytes).into_owned(),
            ));
            let sse = concat!(
                "event: response.output_item.done\n",
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"msg_b_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"B_OK\"}]}}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_b_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
            );
            http::Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(http_body_util::Full::new(Bytes::from(sse)))
                .unwrap()
        }
    })
    .await;

    let make_codex_node = |id: &str, tier: u16| BackendNodeConfig {
        node_key: NodeKey::from(format!("codex_vm:{id}")),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        provider: Provider::Openai,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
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
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };
    let member = |id: &str, order: i32| PoolMemberConfig {
        node_key: NodeKey::from(format!("codex_vm:{id}")),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        member_order: order,
        prompt_mask_override: None,
    };
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-codex-sq"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![make_codex_node("cvm-a", 10), make_codex_node("cvm-b", 5)],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                slot_switch_enqueue_buffer_ms: BUFFER_MS,
                members: vec![member("cvm-a", 1), member("cvm-b", 2)],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    super::session_identity_and_codex::prefer_codex_slot_a(&eng);
    let vm = |id: &str, acct: &str, url: &str| gateway_store::VmRuntimeRecord {
        vm_id: CompactString::from(id),
        node_key: CompactString::from(format!("codex_vm:{id}")),
        dataplane: CompactString::const_new("http_mock"),
        account_id: Some(CompactString::from(acct)),
        proxy_url: Some(url.to_owned()),
        schedulable: true,
        ..Default::default()
    };
    let fleet = Arc::new(VmFleetStore {
        routing: json!({
            "failover": { "max_account_switches": 3, "max_same_account_retries": 0 }
        }),
        vms: vec![
            vm("cvm-a", "acct-codex-a", &url_a),
            vm("cvm-b", "acct-codex-b", &url_b),
        ],
    });
    let runner = FailoverRunner::new(
        Arc::clone(&eng),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(StubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-codex-sq"),
        status: CompactString::const_new("active"),
        ..Default::default()
    };
    let mut hdrs = HeaderMap::new();
    hdrs.insert("session-id", HeaderValue::from_static("sess-codex-sq-1"));
    hdrs.insert("thread-id", HeaderValue::from_static("old-caller-thread"));
    hdrs.insert(
        "x-codex-turn-state",
        HeaderValue::from_static("stale-turn-state-token"),
    );
    let turn = |req_id: &'static str, input: Value| UnifiedRequestContext {
        request_id: CompactString::const_new(req_id),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: hdrs.clone(),
        raw_body: Bytes::from(
            serde_json::to_vec(&json!({
                "model": "gpt-5.4",
                "stream": true,
                "prompt_cache_key": "sess-codex-sq-1",
                "input": input
            }))
            .unwrap(),
        ),
        api_key: api_key.clone(),
        client_ip: None,
        device_id: None,
    };
    let drain = |out: UnifiedExecutionOutcome| async move {
        match out {
            UnifiedExecutionOutcome::Stream(mut s) => {
                assert_eq!(s.status, StatusCode::OK);
                let mut buf = Vec::new();
                while let Some(c) = s.body_rx.recv().await {
                    buf.extend_from_slice(&c);
                }
                String::from_utf8_lossy(&buf).into_owned()
            }
            other => panic!("expected Stream 200 OK, got {other:?}"),
        }
    };

    // Turn 1 lands on cvm-a and records `enc_owner_a_sq_1 -> acct-codex-a`.
    let out_t1 = runner
        .execute_unified(turn(
            "req-sq-t1",
            json!([{ "role": "user", "content": "turn 1" }]),
        ))
        .await
        .unwrap();
    assert!(drain(out_t1).await.contains("A_OK"));

    // Turn 2: cvm-a answers 503 -> 30s ban -> switch ticket -> buffer -> sanitize -> cvm-b.
    let out_t2 = runner
        .execute_unified(turn(
            "req-sq-t2",
            json!([
                { "role": "user", "content": "turn 1" },
                {
                    "type": "reasoning",
                    "id": "rs_a_1",
                    "summary": [{ "type": "summary_text", "text": "plan a" }],
                    "encrypted_content": "enc_owner_a_sq_1"
                },
                { "role": "user", "content": "turn 2" }
            ]),
        ))
        .await
        .unwrap();
    assert!(drain(out_t2).await.contains("B_OK"));

    assert_eq!(
        eng.transient_ban_snapshot("codex_vm:cvm-a").1,
        Some(scheduler_proto::TransientBanCause::Server5xx),
        "the 503 must ban cvm-a for 30s"
    );
    let failed_at = a_failed_at.lock().unwrap().expect("cvm-a answered 503");
    let b_reqs = b_captured.lock().unwrap();
    assert_eq!(b_reqs.len(), 1, "exactly one dispatch to the new slot");
    let (arrived, ref h0, ref b0) = b_reqs[0];
    assert!(
        arrived.duration_since(failed_at) >= Duration::from_millis(BUFFER_MS),
        "the new slot must not be dispatched before the switch enqueue buffer"
    );
    let new_sid = h0.get("session-id").expect("session-id present").clone();
    assert_eq!(h0.get("thread-id"), Some(&new_sid));
    assert_ne!(new_sid, "old-caller-thread");
    assert!(!h0.contains_key("x-codex-turn-state"));
    assert!(
        !b0.contains("enc_owner_a_sq_1"),
        "foreign encrypted_content must be stripped before dispatch to the new slot"
    );

    srv_a.abort();
    srv_b.abort();
}

pub(super) async fn anthropic_advisor_result_unprocessable_400_self_heals_on_same_slot_without_session_ban()
 {
    use http_body_util::BodyExt;
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    struct RecordingBanGate {
        bans: Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl gateway_risk::PreDispatchGate for RecordingBanGate {
        async fn evaluate(
            &self,
            _: &gateway_risk::PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, gateway_risk::RiskError> {
            Ok(PreDispatchDecision::Allow)
        }
        async fn record_upstream_400_refusal_or_session_ban(
            &self,
            _: &gateway_store::RiskPrincipal,
            request_id: &str,
            http_status: u16,
            error_code: Option<&str>,
            _: &str,
            _: Option<&str>,
        ) -> Result<Option<gateway_store::BanRecord>, gateway_risk::RiskError> {
            self.bans
                .lock()
                .unwrap()
                .push(format!("{request_id}:{http_status}:{error_code:?}"));
            Ok(None)
        }
    }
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

    const ENC: &str = "enc_adv_e2e_unprocessable_blob_0001";
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);
    let (base_url, srv_handle) = spawn_qa_mock_server(move |req| {
        let cap = Arc::clone(&cap_srv);
        async move {
            let body_bytes = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let n = {
                let mut guard = cap.lock().unwrap();
                guard.push(String::from_utf8_lossy(&body_bytes).into_owned());
                guard.len()
            };
            if n == 1 {
                http::Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        r#"{"type":"error","error":{"type":"invalid_request_error","message":"Advisor tool result content could not be processed."}}"#,
                    )))
                    .unwrap()
            } else {
                let ok_sse = concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_adv_heal\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                    "event: content_block_start\n",
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ADVISOR_HEALED_OK\"}}\n\n",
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
                    .body(http_body_util::Full::new(Bytes::from(ok_sse)))
                    .unwrap()
            }
        }
    })
    .await;

    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-adv-heal"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("api_endpoint:ant-adv"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ant-adv"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:ant-adv"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ant-adv"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    member_order: 1,
                    prompt_mask_override: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": { "max_account_switches": 1 },
            "anthropic": { "official_cc_passthrough_enabled": false }
        }),
        endpoints: vec![make_qa_endpoint("ant-adv", &base_url, "anthropic", true)],
    });
    let gate = Arc::new(RecordingBanGate {
        bans: Mutex::new(Vec::new()),
    });
    let runner = FailoverRunner::new(
        Arc::clone(&eng),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        gate.clone(),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(StubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );

    let body = json!({
        "model": "claude-sonnet-5-5",
        "stream": true,
        "max_tokens": 64,
        "tools": [{"type": "advisor_20260301", "name": "advisor", "model": "claude-opus-5-5"}],
        "messages": [
            {"role": "user", "content": "plan it"},
            {"role": "assistant", "content": [
                {"type": "server_tool_use", "id": "srvtoolu_01AdvHealPairIdAAAAAAA", "name": "advisor", "input": {}},
                {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_01AdvHealPairIdAAAAAAA",
                 "content": {"type": "advisor_redacted_result", "encrypted_content": ENC}},
                {"type": "text", "text": "KEEP_PRIOR_ANSWER"}
            ]},
            {"role": "user", "content": "continue"}
        ]
    });
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-adv-heal"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-adv-heal"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let mut stream_resp = match out {
        UnifiedExecutionOutcome::Stream(s) => s,
        other => panic!("expected healed Stream 200 OK, got {other:?}"),
    };
    assert_eq!(stream_resp.status, StatusCode::OK);
    let mut raw_collected = Vec::new();
    while let Some(chunk) = stream_resp.body_rx.recv().await {
        raw_collected.extend_from_slice(&chunk);
    }
    assert!(String::from_utf8_lossy(&raw_collected).contains("ADVISOR_HEALED_OK"));

    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "expected 1 failing + 1 healed same-slot hop");
    assert!(
        reqs[0].contains(ENC),
        "first hop must replay the advisor blob"
    );
    assert!(
        !reqs[1].contains(ENC) && !reqs[1].contains("srvtoolu_01AdvHealPairIdAAAAAAA"),
        "healed hop must strip the advisor pair: {}",
        reqs[1]
    );
    assert!(reqs[1].contains("KEEP_PRIOR_ANSWER"));
    assert!(
        gate.bans.lock().unwrap().is_empty(),
        "advisor self-heal must not write a 10m session ban"
    );
    assert!(
        !gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            ENC, "", false
        )
    );
    assert!(is_advisor_tool_result_unprocessable_400(
        StatusCode::BAD_REQUEST,
        r#"{"error":{"message":"messages.1.content.1: advisor_tool_result content could not be processed"}}"#
    ));
    assert!(!is_advisor_tool_result_unprocessable_400(
        StatusCode::BAD_GATEWAY,
        "Advisor tool result content could not be processed."
    ));

    srv_handle.abort();
}

pub(super) async fn pre_ttfb_lease_heartbeat_keeps_short_ttl_lease_alive_past_expiry() {
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        AcquireRequest, ApiKeyScope, BackendNodeConfig, BootstrapRequest, ConfigSnapshot,
        MemberRole, ModelFamily, NodeKey, NodeType, PoolBindingMode, PoolConfig, PoolId,
        PoolMemberConfig, Role,
    };

    let eng = Arc::new(SchedulerEngine::new(EngineOptions {
        lease_ttl_ms: 120,
        ..EngineOptions::default()
    }));
    let pool = PoolConfig {
        id: PoolId::const_new("p_hb"),
        members: vec![PoolMemberConfig {
            node_key: NodeKey::from("claude_vm:vm1"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm1"),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        }],
        ..Default::default()
    };
    let node: BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "claude_vm:vm1",
        "node_type": "claude_vm",
        "node_id": "vm1",
        "provider": "anthropic",
        "enabled": true,
        "weight_tier": 8,
        "sub_weight": 10,
        "capacity": {
            "max_concurrency": 1,
            "max_sessions": 1
        }
    }))
    .unwrap();
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_hb"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![node],
            ..Default::default()
        },
        ..Default::default()
    });

    let acq = eng
        .acquire(AcquireRequest {
            request_id: CompactString::const_new("req_hb_1"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep_hb"),
            min_config_version: 0,
            origin_pool_id: PoolId::const_new("p_hb"),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                api_key_id: CompactString::const_new("k1"),
                pool_binding_mode: PoolBindingMode::LegacyScope,
                default_pool_id: Some(PoolId::const_new("p_hb")),
                allowed_pool_ids: vec![PoolId::const_new("p_hb")],
                ..Default::default()
            },
            model: CompactString::const_new("claude-sonnet-4-6"),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic"),
            machine_id: None,
            session_id: CompactString::const_new("sess_hb_1"),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: Some(CompactString::const_new("header")),
            parent_session_id: None,
            is_ephemeral_probe: false,
            no_queue: true,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: vec![],
            keep_pin_on_model_gate: false,
            model_gated_node_keys: vec![],
            skip_session_gate: false,
            session_affinity_first: true,
            continuing_node_keys: vec![],
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            transient_tried_nodes: vec![],
            is_tool_continuation: false,
            ..Default::default()
        })
        .await
        .unwrap();

    let mut hb_guard =
        ActiveLeaseHeartbeatGuard::spawn(Arc::clone(&eng), acq.lease_id.clone(), None);
    // Sleep longer than 2x lease_ttl_ms (280ms > 120ms) while running reap_expired()
    for _ in 0..7 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            eng.reap_expired(),
            0,
            "active lease must NOT be prematurely reaped while pre-TTFB heartbeat is running"
        );
        assert_eq!(eng.node_inflight("claude_vm:vm1"), 1);
    }
    hb_guard.stop();

    // After heartbeat stops and TTL elapses, reap_expired reclaims the lease cleanly.
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(eng.reap_expired(), 1);
    assert_eq!(eng.node_inflight("claude_vm:vm1"), 0);
}

pub(super) async fn execute_unified_replaces_blockable_400_client_copy_with_1m_ban_and_tracks_reasoning_extraction()
 {
    use gateway_risk::UnifiedPreDispatchGate;
    use gateway_store::{
        BanRecord, RefusalPolicySnapshot, RiskDataStore, RiskPrincipal, ViolationEvent,
    };
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    struct CopyRiskStore {
        snapshot: Arc<RefusalPolicySnapshot>,
        active_ban: Mutex<Option<BanRecord>>,
        recorded_bans: Arc<Mutex<Vec<(String, u64)>>>,
    }
    #[async_trait::async_trait]
    impl RiskDataStore for CopyRiskStore {
        fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
            Arc::clone(&self.snapshot)
        }
        async fn find_device_or_session_ban(
            &self,
            _: &RiskPrincipal,
        ) -> Result<Option<BanRecord>, gateway_store::StoreError> {
            Ok(self.active_ban.lock().unwrap().clone())
        }
        async fn record_violation(
            &self,
            event: ViolationEvent,
        ) -> Result<Option<BanRecord>, gateway_store::StoreError> {
            let mut guard = self.recorded_bans.lock().unwrap();
            guard.push((event.kind.to_string(), 0));
            Ok(None)
        }
        async fn record_session_ban(
            &self,
            _principal: &RiskPrincipal,
            session_id: &str,
            _request_id: &str,
            reason: &str,
            ttl_ms: u64,
            now_ms: u64,
        ) -> Result<Option<BanRecord>, gateway_store::StoreError> {
            self.recorded_bans
                .lock()
                .unwrap()
                .push((reason.to_owned(), ttl_ms));
            let ban = BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(session_id),
                reason: reason.to_owned(),
                http_status: 400,
                expires_at_ms: Some(now_ms + ttl_ms),
            };
            *self.active_ban.lock().unwrap() = Some(ban.clone());
            Ok(Some(ban))
        }
    }

    struct CaptureLogSink {
        usage_rows: Arc<Mutex<Vec<UsageLogRow>>>,
    }
    #[async_trait::async_trait]
    impl gateway_store::LogSink for CaptureLogSink {
        fn enqueue_usage(&self, row: UsageLogRow) {
            self.usage_rows.lock().unwrap().push(row);
        }
        fn record_live_recent(&self, row: &UsageLogRow, _completed_at_ms: u64) {
            self.usage_rows.lock().unwrap().push(row.clone());
        }
        fn enqueue_attempt(&self, _: gateway_store::RequestAttemptRow) {}
        fn enqueue_debug(&self, _: gateway_store::RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &gateway_store::InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(
            &self,
            _: Duration,
        ) -> Result<gateway_store::DrainStats, gateway_store::StoreError> {
            Ok(gateway_store::DrainStats::default())
        }
    }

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

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&upstream_hits);
    let (base_url, srv_handle) = spawn_qa_mock_server(move |_req| {
        let hit = hits_clone.fetch_add(1, Ordering::SeqCst);
        async move {
            if hit == 0 {
                let err_body = serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "invalid_request_error",
                        "message": "messages.1: `tool_use` ids were found without `tool_result` blocks immediately after: toolu_01abc"
                    }
                });
                http::Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        serde_json::to_vec(&err_body).unwrap(),
                    )))
                    .unwrap()
            } else {
                let refusal_body = serde_json::json!({
                    "id": "msg_re",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{ "type": "text", "text": "Cannot assist with extracting reasoning." }],
                    "stop_reason": "refusal",
                    "stop_details": { "type": "refusal", "category": "reasoning_extraction" },
                    "usage": { "input_tokens": 12, "output_tokens": 9 }
                });
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        serde_json::to_vec(&refusal_body).unwrap(),
                    )))
                    .unwrap()
            }
        }
    })
    .await;

    let clock = Arc::new(ManualClock::new(40_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-400-copy"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("api_endpoint:ant-copy"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ant-copy"),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:ant-copy"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ant-copy"),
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
        endpoints: vec![make_qa_endpoint("ant-copy", &base_url, "anthropic", true)],
    });
    let recorded_bans = Arc::new(Mutex::new(Vec::new()));
    let mut snap = RefusalPolicySnapshot::default();
    snap.settings.insert(
        "risk_audit_policy".to_owned(),
        json!({
            "session_block_minutes": 1,
            "commercial_400_notice_enabled": true,
            "commercial_400_preset": "commercial_warn"
        }),
    );
    let risk_store = Arc::new(CopyRiskStore {
        snapshot: Arc::new(snap),
        active_ban: Mutex::new(None),
        recorded_bans: Arc::clone(&recorded_bans),
    });
    let usage_rows = Arc::new(Mutex::new(Vec::new()));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(CaptureLogSink {
            usage_rows: Arc::clone(&usage_rows),
        }),
        Arc::new(UnifiedPreDispatchGate::new(
            Arc::clone(&risk_store) as Arc<dyn RiskDataStore>
        )),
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
        id: CompactString::const_new("ak-copy"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };

    let make_req = |req_id: &str, sess_id: &str| {
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        hdrs.insert(
            "x-claude-code-session-id",
            HeaderValue::from_str(sess_id).unwrap(),
        );
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: hdrs,
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "stream": false,
                    "max_tokens": 64,
                    "messages": [{ "role": "user", "content": "Hello" }]
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    // 1) First hit: upstream returns tool_pair_broken 400 -> client receives localized copy,
    //    raw message stays in UsageLogRow, and session is banned for 1 minute (60_000 ms).
    let res1 = runner
        .execute_unified(make_req("req-400-1", "sess-copy-1"))
        .await
        .unwrap();
    let imm1 = match res1 {
        UnifiedExecutionOutcome::Immediate(r) => r,
        _ => panic!("expected immediate 400 response"),
    };
    assert_eq!(imm1.status.as_u16(), 400);
    let body1 = String::from_utf8_lossy(&imm1.body);
    assert!(body1.contains("client_protocol_400_guard"), "got: {body1}");
    assert!(body1.contains("工具调用历史配对损坏"), "got: {body1}");
    assert!(
        !body1.contains("toolu_01abc"),
        "raw upstream 400 text should be replaced on client response: {body1}"
    );

    let rows = usage_rows.lock().unwrap().clone();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0]
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("toolu_01abc")
    );
    let details1: Value = serde_json::from_str(
        rows[0]
            .error_details
            .as_deref()
            .expect("triggering 400 usage row must record structured error_details"),
    )
    .unwrap();
    assert_eq!(details1["ban_reason"], "upstream_400:tool_pair_broken");
    assert_eq!(details1["upstream_status"], 400);

    // 2) Repeat hit on same banned session: pre-dispatch blocks with dynamic copy, not generic string
    let res2 = runner
        .execute_unified(make_req("req-400-2", "sess-copy-1"))
        .await
        .unwrap();
    let imm2 = match res2 {
        UnifiedExecutionOutcome::Immediate(r) => r,
        _ => panic!("expected pre-dispatch 400 block"),
    };
    assert_eq!(imm2.status.as_u16(), 400);
    let body2 = String::from_utf8_lossy(&imm2.body);
    assert!(body2.contains("工具调用历史配对损坏"), "got: {body2}");
    assert!(!body2.contains("此会话已封禁，请开启新会话。"));
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);

    let rows2 = usage_rows.lock().unwrap().clone();
    assert_eq!(rows2.len(), 2);
    let details2: Value = serde_json::from_str(
        rows2[1]
            .error_details
            .as_deref()
            .expect("pre-dispatch blocked usage row must record structured error_details"),
    )
    .unwrap();
    assert_eq!(details2["ban_scope"], "session");
    assert_eq!(details2["ban_reason"], "upstream_400:tool_pair_broken");

    // 3) Clear active ban and trigger 200 non-stream refusal: HTTP 200 must NOT record a ban
    //    (only genuine upstream HTTP 400 responses may ban a session).
    *risk_store.active_ban.lock().unwrap() = None;
    let _res3 = runner
        .execute_unified(make_req("req-re-3", "sess-copy-2"))
        .await
        .unwrap();

    let bans = recorded_bans.lock().unwrap().clone();
    assert!(
        bans.iter()
            .any(|(reason, ttl)| reason == "upstream_400:tool_pair_broken" && *ttl == 60_000),
        "expected 60_000ms session ban for tool_pair_broken, got: {bans:?}"
    );
    assert!(
        !bans
            .iter()
            .any(|(reason, _)| reason == "upstream:reasoning_extraction"),
        "HTTP 200 refusal must not record a session ban, got: {bans:?}"
    );

    srv_handle.abort();
}

pub(super) async fn upstream_refusal_stalled_risk_store_retains_inflight_token_and_respects_deadline()
 {
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct GatedRefusalGate {
        refusal_done: Arc<AtomicUsize>,
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl gateway_risk::PreDispatchGate for GatedRefusalGate {
        async fn evaluate(
            &self,
            _: &gateway_risk::PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, gateway_risk::RiskError> {
            Ok(PreDispatchDecision::Allow)
        }
        async fn record_upstream_400_refusal_or_session_ban(
            &self,
            _: &gateway_store::RiskPrincipal,
            _: &str,
            _: u16,
            _: Option<&str>,
            _: &str,
            _: Option<&str>,
        ) -> Result<Option<gateway_store::BanRecord>, gateway_risk::RiskError> {
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            self.refusal_done.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }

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

    let (url, srv) = spawn_qa_mock_server(move |_req| async move {
        http::Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(Bytes::from_static(
                br#"{"type":"error","error":{"type":"invalid_request_error","message":"Output blocked by content filtering policy"}}"#,
            )))
            .unwrap()
    })
    .await;

    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-refusal-inflight"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-refusal"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-refusal"),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm-refusal"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-refusal"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    member_order: 1,
                    prompt_mask_override: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    struct VmFleetStore {
        routing: Value,
        vms: Vec<gateway_store::VmRuntimeRecord>,
    }
    impl FleetSnapshotStore for VmFleetStore {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: self.routing.clone(),
                ..Default::default()
            })
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .iter()
                .find(|v| v.vm_id.as_str() == vm_id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms.iter().cloned().map(Arc::new).collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Err(gateway_store::StoreError::NotFound("no token".into()))
        }
    }

    let fleet = Arc::new(VmFleetStore {
        routing: json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 150
            }
        }),
        vms: vec![gateway_store::VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-refusal"),
            node_key: CompactString::const_new("claude_vm:vm-refusal"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("vm-refusal")),
            proxy_url: Some(url),
            schedulable: true,
            ..Default::default()
        }],
    });

    let refusal_done = Arc::new(AtomicUsize::new(0));
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(GatedRefusalGate {
        refusal_done: Arc::clone(&refusal_done),
        gate_open: Arc::clone(&gate_open),
        gate_notify: Arc::clone(&gate_notify),
    });
    let runner = FailoverRunner::new(
        Arc::clone(&eng),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        gate,
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(StubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );

    let inflight_marker = Arc::new(());
    let inflight_token: Arc<dyn std::any::Any + Send + Sync> =
        Arc::clone(&inflight_marker) as Arc<dyn std::any::Any + Send + Sync>;
    let t0 = Instant::now();
    let out = runner
        .execute_unified_with_deadline(
            UnifiedRequestContext {
                request_id: CompactString::const_new("req-refusal-stalled"),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":"hello"}]}"#,
                ),
                api_key: ApiKeyAuthRecord {
                    id: CompactString::const_new("ak-refusal"),
                    status: CompactString::const_new("active"),
                    ..Default::default()
                },
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            },
            None,
            None,
            Some(inflight_token),
        )
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(rendered) = out else {
        panic!("expected Immediate 400");
    };
    assert_eq!(rendered.status, StatusCode::BAD_REQUEST);
    assert!(
        t0.elapsed() < Duration::from_millis(350),
        "upstream refusal record stalled past pre-commit deadline: {:?}",
        t0.elapsed()
    );
    assert_eq!(refusal_done.load(Ordering::SeqCst), 0);
    assert_eq!(
        Arc::strong_count(&inflight_marker),
        2,
        "detached refusal risk write must retain inflight_token until completion"
    );

    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while (refusal_done.load(Ordering::SeqCst) == 0 || Arc::strong_count(&inflight_marker) > 1)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(refusal_done.load(Ordering::SeqCst), 1);
    assert_eq!(Arc::strong_count(&inflight_marker), 1);
    assert_eq!(eng.health().active_leases, 0);

    srv.abort();
}

pub(super) async fn upstream_400_copy_distinguishes_unblocked_from_timed_out_risk_store() {
    use gateway_risk::{UPSTREAM_400_BLOCK_SETTING, UnifiedPreDispatchGate};
    use gateway_store::{
        BanRecord, RefusalPolicySnapshot, RiskDataStore, RiskPrincipal, ViolationEvent,
    };
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct ControllableRiskStore {
        snapshot: Arc<RefusalPolicySnapshot>,
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
        recorded_bans: Arc<Mutex<Vec<String>>>,
        session_ban_done: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl RiskDataStore for ControllableRiskStore {
        fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
            Arc::clone(&self.snapshot)
        }
        async fn find_device_or_session_ban(
            &self,
            _: &RiskPrincipal,
        ) -> Result<Option<BanRecord>, gateway_store::StoreError> {
            Ok(None)
        }
        async fn record_violation(
            &self,
            _: ViolationEvent,
        ) -> Result<Option<BanRecord>, gateway_store::StoreError> {
            Ok(None)
        }
        async fn record_session_ban(
            &self,
            _principal: &RiskPrincipal,
            session_id: &str,
            _request_id: &str,
            reason: &str,
            ttl_ms: u64,
            now_ms: u64,
        ) -> Result<Option<BanRecord>, gateway_store::StoreError> {
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            self.recorded_bans
                .lock()
                .unwrap()
                .push(format!("{session_id}:{reason}"));
            self.session_ban_done.fetch_add(1, Ordering::SeqCst);
            Ok(Some(BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(session_id),
                reason: reason.to_owned(),
                http_status: 400,
                expires_at_ms: Some(now_ms + ttl_ms),
            }))
        }
    }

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

    let (base_url, srv_handle) = spawn_qa_mock_server(move |_req| async move {
        let err_body = serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "messages.1: `tool_use` ids were found without `tool_result` blocks immediately after: toolu_01timeout"
            }
        });
        http::Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(Bytes::from(
                serde_json::to_vec(&err_body).unwrap(),
            )))
            .unwrap()
    })
    .await;

    let build_runner = |snap: RefusalPolicySnapshot,
                        gate_open: Arc<AtomicBool>,
                        gate_notify: Arc<tokio::sync::Notify>,
                        recorded_bans: Arc<Mutex<Vec<String>>>,
                        session_ban_done: Arc<AtomicUsize>| {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-400-timeout-copy"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: NodeKey::from("api_endpoint:ant-timeout-copy"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ant-timeout-copy"),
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:ant-timeout-copy"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ant-timeout-copy"),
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
            routing: json!({
                "failover": {
                    "max_account_switches": 0,
                    "total_retry_deadline_ms": 150
                }
            }),
            endpoints: vec![make_qa_endpoint(
                "ant-timeout-copy",
                &base_url,
                "anthropic",
                true,
            )],
        });
        let risk_store = Arc::new(ControllableRiskStore {
            snapshot: Arc::new(snap),
            gate_open,
            gate_notify,
            recorded_bans,
            session_ban_done,
        });
        FailoverRunner::new(
            engine,
            Arc::new(QaTestAuthStore),
            fleet.clone(),
            Arc::new(QaTestLogSink),
            Arc::new(UnifiedPreDispatchGate::new(
                risk_store as Arc<dyn RiskDataStore>,
            )),
            Arc::new(crate::crag_uds::CragUdsClient::new(
                std::path::PathBuf::from("/virtual"),
                fleet,
                Arc::new(StubLicense),
            )),
            Arc::new(crate::api_direct::ApiDirectClient::new(
                Duration::from_secs(5),
            )),
        )
    };

    let make_req = |req_id: &str, sess_id: Option<&str>| {
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        if let Some(sid) = sess_id {
            hdrs.insert(
                "x-claude-code-session-id",
                HeaderValue::from_str(sid).unwrap(),
            );
        }
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: hdrs,
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "stream": false,
                    "max_tokens": 64,
                    "messages": [{ "role": "user", "content": "Hello" }]
                }))
                .unwrap(),
            ),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-timeout-copy"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        }
    };

    // 1) Stalled risk store (timeout) with session_id + session blocking enabled (default):
    //    background task will still write the session ban, so copy MUST treat session as blocked
    //    instead of telling the user to retry in the same session.
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());
    let recorded_bans = Arc::new(Mutex::new(Vec::new()));
    let session_ban_done = Arc::new(AtomicUsize::new(0));
    let mut stalled_snap = RefusalPolicySnapshot::default();
    stalled_snap.settings.insert(
        "risk_audit_policy".to_owned(),
        json!({ "commercial_400_notice_enabled": false }),
    );
    let stalled_runner = build_runner(
        stalled_snap,
        Arc::clone(&gate_open),
        Arc::clone(&gate_notify),
        Arc::clone(&recorded_bans),
        Arc::clone(&session_ban_done),
    );
    let res_stalled = stalled_runner
        .execute_unified(make_req("req-u400-stalled", Some("sess-stalled-1")))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(imm_stalled) = res_stalled else {
        panic!("expected immediate 400 on stalled refusal store");
    };
    assert_eq!(imm_stalled.status, StatusCode::BAD_REQUEST);
    let body_stalled = String::from_utf8_lossy(&imm_stalled.body);
    assert!(
        body_stalled
            .contains("此会话因上游 400 错误（工具调用历史配对损坏）已被封锁，请开启新会话。"),
        "timed-out refusal write with session_id must use blocked copy, got: {body_stalled}"
    );
    assert_eq!(session_ban_done.load(Ordering::SeqCst), 0);
    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while session_ban_done.load(Ordering::SeqCst) == 0
        && tokio::time::Instant::now() < wait_deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        recorded_bans.lock().unwrap().as_slice(),
        &["sess-stalled-1:upstream_400:tool_pair_broken".to_owned()]
    );

    // 2) Confirmed unblocked (upstream 400 session block disabled) with commercial notice OFF:
    let mut unblocked_off_snap = RefusalPolicySnapshot::default();
    unblocked_off_snap
        .settings
        .insert(UPSTREAM_400_BLOCK_SETTING.to_owned(), json!(false));
    unblocked_off_snap.settings.insert(
        "risk_audit_policy".to_owned(),
        json!({ "commercial_400_notice_enabled": false }),
    );
    let unblocked_off_runner = build_runner(
        unblocked_off_snap,
        Arc::new(AtomicBool::new(true)),
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(AtomicUsize::new(0)),
    );
    let res_unblocked_off = unblocked_off_runner
        .execute_unified(make_req("req-u400-unblocked-off", Some("sess-unblocked-1")))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(imm_unblocked_off) = res_unblocked_off else {
        panic!("expected immediate 400 on unblocked refusal");
    };
    // Nothing was blocked, so the caller sees the upstream's own error, not `refusal_guard`.
    let assert_upstream_error = |body: &[u8]| {
        let body: Value = serde_json::from_slice(body).unwrap();
        assert_ne!(body["error"]["code"], "refusal_guard", "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("toolu_01timeout")),
            "{body}"
        );
    };
    assert_upstream_error(&imm_unblocked_off.body);

    // 3) Confirmed unblocked with commercial notice ON:
    let mut unblocked_on_snap = RefusalPolicySnapshot::default();
    unblocked_on_snap
        .settings
        .insert(UPSTREAM_400_BLOCK_SETTING.to_owned(), json!(false));
    unblocked_on_snap.settings.insert(
        "risk_audit_policy".to_owned(),
        json!({
            "commercial_400_notice_enabled": true,
            "commercial_400_preset": "commercial_warn"
        }),
    );
    let unblocked_on_runner = build_runner(
        unblocked_on_snap,
        Arc::new(AtomicBool::new(true)),
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(AtomicUsize::new(0)),
    );
    let res_unblocked_on = unblocked_on_runner
        .execute_unified(make_req("req-u400-unblocked-on", Some("sess-unblocked-2")))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(imm_unblocked_on) = res_unblocked_on else {
        panic!("expected immediate 400 on commercial unblocked refusal");
    };
    assert_upstream_error(&imm_unblocked_on.body);

    // 4) Stalled risk store (timeout) with commercial notice ON and session blocking enabled:
    //    background write will persist the session ban, so commercial copy MUST keep blocked wording.
    let comm_gate_open = Arc::new(AtomicBool::new(false));
    let comm_gate_notify = Arc::new(tokio::sync::Notify::new());
    let comm_recorded_bans = Arc::new(Mutex::new(Vec::new()));
    let comm_ban_done = Arc::new(AtomicUsize::new(0));
    let mut stalled_comm_snap = RefusalPolicySnapshot::default();
    stalled_comm_snap.settings.insert(
        "risk_audit_policy".to_owned(),
        json!({
            "commercial_400_notice_enabled": true,
            "commercial_400_preset": "commercial_warn"
        }),
    );
    let stalled_comm_runner = build_runner(
        stalled_comm_snap,
        Arc::clone(&comm_gate_open),
        Arc::clone(&comm_gate_notify),
        Arc::clone(&comm_recorded_bans),
        Arc::clone(&comm_ban_done),
    );
    let res_stalled_comm = stalled_comm_runner
        .execute_unified(make_req("req-u400-stalled-comm", Some("sess-stalled-comm")))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(imm_stalled_comm) = res_stalled_comm else {
        panic!("expected immediate 400 on stalled commercial refusal");
    };
    let body_stalled_comm = String::from_utf8_lossy(&imm_stalled_comm.body);
    assert!(
        body_stalled_comm.contains("临时封锁当前会话"),
        "timed-out commercial refusal with session blocking enabled must use blocked copy, got: {body_stalled_comm}"
    );
    comm_gate_open.store(true, Ordering::SeqCst);
    comm_gate_notify.notify_waiters();
    let comm_wait_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while comm_ban_done.load(Ordering::SeqCst) == 0
        && tokio::time::Instant::now() < comm_wait_deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        comm_recorded_bans.lock().unwrap().as_slice(),
        &["sess-stalled-comm:upstream_400:tool_pair_broken".to_owned()]
    );

    // 5) Timed-out gate when policy has upstream 400 session blocking disabled:
    //    fallback respects policy intent (`upstream_400_session_block_enabled == false`) and
    //    keeps unblocked copy.
    struct StalledBlockDisabledGate {
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl gateway_risk::PreDispatchGate for StalledBlockDisabledGate {
        async fn evaluate(
            &self,
            _: &gateway_risk::PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, gateway_risk::RiskError> {
            Ok(PreDispatchDecision::Allow)
        }
        async fn record_upstream_400_refusal_or_session_ban(
            &self,
            _: &gateway_store::RiskPrincipal,
            _: &str,
            _: u16,
            _: Option<&str>,
            _: &str,
            _: Option<&str>,
        ) -> Result<Option<gateway_store::BanRecord>, gateway_risk::RiskError> {
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            Ok(None)
        }
        fn upstream_400_session_block_enabled(&self, _is_policy_refusal: bool) -> bool {
            false
        }
    }
    let disabled_gate_open = Arc::new(AtomicBool::new(false));
    let disabled_gate_notify = Arc::new(tokio::sync::Notify::new());
    let disabled_engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    disabled_engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    disabled_engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-400-timeout-disabled"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("api_endpoint:ant-timeout-disabled"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ant-timeout-disabled"),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:ant-timeout-disabled"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ant-timeout-disabled"),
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
    let disabled_fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 150
            }
        }),
        endpoints: vec![make_qa_endpoint(
            "ant-timeout-disabled",
            &base_url,
            "anthropic",
            true,
        )],
    });
    let disabled_runner = FailoverRunner::new(
        disabled_engine,
        Arc::new(QaTestAuthStore),
        disabled_fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(StalledBlockDisabledGate {
            gate_open: Arc::clone(&disabled_gate_open),
            gate_notify: Arc::clone(&disabled_gate_notify),
        }),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            disabled_fleet,
            Arc::new(StubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let res_disabled = disabled_runner
        .execute_unified(make_req(
            "req-u400-timeout-disabled",
            Some("sess-disabled-1"),
        ))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(imm_disabled) = res_disabled else {
        panic!("expected immediate 400 on stalled disabled refusal");
    };
    assert_upstream_error(&imm_disabled.body);
    disabled_gate_open.store(true, Ordering::SeqCst);
    disabled_gate_notify.notify_waiters();

    srv_handle.abort();
}

#[test]
fn claude_retry_veto_survives_both_sse_decoders() {
    use gateway_platform::UpstreamEventDecoder;
    let data = json!({"type":"error", "error":{
        "type":"api_error", "status":503, "retryable":true,
        "message":"interrupted", "details":{"retryable":false}
    }})
    .to_string();
    let native = assemble_native_anthropic_message_from_sse_with_id_map(
        &[(Some("error".into()), data.clone())],
        None,
        None,
        None,
        None,
        None,
    )
    .expect_err("native error frame");
    let mut events = Vec::new();
    ClaudeUpstreamEventDecoder::new()
        .decode_chunk(None, &data, &mut events)
        .unwrap();
    let [FlatStreamEvent::Error(converted)] = events.as_slice() else {
        panic!("expected one converted error");
    };
    assert_eq!((native.status, converted.status), (503, 503));
    assert_eq!((native.retryable, converted.retryable), (false, false));
}

#[tokio::test]
async fn claude_retry_veto_before_first_sse_frame() {
    use super::thinking_signature_repair::exec_anthropic_json_or_sse;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for veto in ["none", "header", "response_headers"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let server = tokio::spawn(async move {
            let header = if veto == "header" {
                "x-should-failover: false\r\n"
            } else {
                ""
            };
            let mut body = ": ping\n\n".to_owned();
            if veto == "response_headers" {
                // A data-only control frame larger than the raw diagnostic capture limit.
                let frame = json!({"type":"response_headers", "headers":{
                    "X-Should-Failover":"False", "x-padding":"a".repeat(65536)
                }});
                body.push_str(&format!("data: {frame}\n\n"));
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() + 200
            );
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 16384];
                if socket.read(&mut buf).await.unwrap() != 0 {
                    seen.fetch_add(1, Ordering::SeqCst);
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.shutdown().await.unwrap();
                }
            }
        });
        let (runner, _) = claude_slot_pair(
            url.clone(),
            url,
            json!({"failover":{"max_account_switches":1}}),
        );
        let (status, _) = exec_anthropic_json_or_sse(
            &runner,
            "req-disconnect",
            json!({
                "model":"claude-sonnet-4-6", "stream":true,"max_tokens":128000,
                "messages":[{"role":"user", "content":"hello"}]
            }),
        )
        .await;
        server.abort();
        assert!(status >= 400);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            if veto == "none" { 2 } else { 1 },
            "veto={veto}"
        );
    }
}

async fn claude_error_dispatches(
    endpoint_kind: &InboundEndpointKind,
    path: &str,
    request: Bytes,
    http_status: u16,
    body: Bytes,
    header_veto: bool,
) -> (usize, usize, String) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let slot = |index: usize| {
        let hits = hits.clone();
        let body = body.clone();
        spawn_qa_mock_server(move |_| {
            hits[index].fetch_add(1, Ordering::SeqCst);
            let mut reply = http::Response::builder().status(http_status).header(
                "content-type",
                if http_status == 200 {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            );
            if header_veto {
                reply = reply.header("x-should-failover", "false");
            }
            let response = reply.body(http_body_util::Full::new(body.clone())).unwrap();
            async move { response }
        })
    };
    let (a, primary) = slot(0).await;
    let (b, backup) = slot(1).await;
    let (runner, _) = claude_slot_pair(
        a,
        b,
        json!({
            "failover":{"max_account_switches":1, "signature_repair":true},
            "compatibility":{"preserve_thinking_signatures":true}
        }),
    );
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: "req-veto".into(),
            method: "POST".into(),
            path: path.into(),
            endpoint_kind: endpoint_kind.clone(),
            headers: HeaderMap::new(),
            raw_body: request,
            api_key: ApiKeyAuthRecord {
                id: "ak-veto".into(),
                status: "active".into(),
                tier_policy: Some(json!({"category":"api"})),
                allowed_pool_ids: vec!["__virtual_claude__".into()],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let mut output = Vec::new();
    match outcome {
        UnifiedExecutionOutcome::Stream(mut response) => {
            while let Some(chunk) = response.body_rx.recv().await {
                output.extend_from_slice(&chunk);
            }
        }
        UnifiedExecutionOutcome::Immediate(response) => {
            assert!(response.status.is_client_error() || response.status.is_server_error());
            if http_status == 409 {
                assert_eq!(response.status, StatusCode::CONFLICT);
            }
        }
        other => panic!("unexpected {other:?}"),
    }
    primary.abort();
    backup.abort();
    (
        hits[0].load(Ordering::SeqCst),
        hits[1].load(Ordering::SeqCst),
        String::from_utf8_lossy(&output).into_owned(),
    )
}

#[tokio::test]
async fn claude_retry_veto_counts_dispatches() {
    const PARTIAL: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_a\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[]}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial-answer\"}}\n\n",
    );
    const SIGNATURE: &str = "messages.1.content.0: Invalid `signature` in `thinking` block";
    const BETA: &str =
        "Unexpected value(s) 'advanced-tool-use-2025-11-20' for the 'anthropic-beta' header.";
    const ADVISOR: &str = "Advisor tool result content could not be processed";
    let mut failures = Vec::new();
    // Use the native Messages path without enabling the small max_tokens output limiter.
    let messages = json!({"model":"claude-sonnet-4-6", "max_tokens":128000,
        "messages":[{"role":"user", "content":"hello"}]});
    let responses = json!({"model":"claude-sonnet-4-6", "input":"hello"});
    // Each case gets fresh slots so a previous cooldown cannot mask a second dispatch.
    for (kind, message, http_status, partial) in [
        ("api_error", "interrupted", 200, false),
        ("authentication_error", "expired", 200, false),
        ("rate_limit_error", "slow down", 200, false),
        ("api_error", "interrupted", 200, true),
        ("api_error", "interrupted", 503, false),
        ("invalid_request_error", SIGNATURE, 200, false),
        ("invalid_request_error", SIGNATURE, 400, false),
        ("invalid_request_error", ADVISOR, 400, false),
        ("invalid_request_error", BETA, 400, false),
        (
            "partial_provider_output_nonretryable",
            "interrupted",
            409,
            false,
        ),
    ] {
        for (endpoint_kind, path, request) in [
            (
                InboundEndpointKind::AnthropicMessages,
                "/v1/messages",
                &messages,
            ),
            (
                InboundEndpointKind::OpenAiChatCompletions,
                "/v1/chat/completions",
                &messages,
            ),
            (
                InboundEndpointKind::OpenAiResponsesHttp,
                "/v1/responses",
                &responses,
            ),
        ] {
            if path != "/v1/messages" && (http_status != 200 || message == SIGNATURE) {
                continue;
            }
            for stream in [false, true] {
                if http_status != 200 && stream {
                    continue;
                }
                let mut request = request.clone();
                request["stream"] = json!(stream);
                for veto in ["none", "body", "header", "response_headers"] {
                    if veto == "response_headers" && http_status != 200 {
                        continue;
                    }
                    let mut error =
                        json!({"type":"error", "error":{"type":kind,"message":message}});
                    if veto == "body" {
                        error["error"]["details"] = json!({"retryable":false});
                    }
                    let mut body = if http_status == 200 {
                        let prefix = if partial { PARTIAL } else { "" };
                        if kind == "authentication_error" {
                            format!("data: {error}")
                        } else {
                            format!("{prefix}event: error\ndata: {error}\n\n")
                        }
                    } else {
                        error.to_string()
                    };
                    // A wrap slot may have sent HTTP 200 before the provider responded.
                    if veto == "response_headers" {
                        body.insert_str(0, "event: response_headers\ndata: {\"type\":\"response_headers\",\"headers\":{\"x-should-failover\":\"false\"}}\n\n");
                    }
                    let (first, backup, output) = claude_error_dispatches(
                        &endpoint_kind,
                        path,
                        Bytes::from(request.to_string()),
                        http_status,
                        Bytes::from(body),
                        veto == "header",
                    )
                    .await;
                    let counts = (first, backup);
                    let expected = if veto != "none" || http_status == 409 || (partial && stream) {
                        (1, 0)
                    } else if kind == "invalid_request_error" {
                        (2, 0)
                    } else {
                        (1, 1)
                    };
                    let case = format!(
                        "{path} stream={stream} partial={partial} {http_status} {kind} {message} {veto}"
                    );
                    if counts != expected {
                        failures.push(format!("{case}: {counts:?} expected {expected:?}"));
                    }
                    if stream && partial {
                        assert!(output.contains("partial-answer"), "{case}");
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn claude_slot_pair(
    a_url: String,
    b_url: String,
    routing: Value,
) -> (FailoverRunner, Arc<scheduler_core::ManualClock>) {
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    struct SlotFleet(Vec<gateway_store::VmRuntimeRecord>, Value);
    impl FleetSnapshotStore for SlotFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: self.1.clone(),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.0
                .iter()
                .find(|v| v.vm_id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.0.iter().cloned().map(Arc::new).collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("slot-tok"))
        }
    }

    struct SlotLicense;
    impl gateway_risk::CragLicenseVerifier for SlotLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let clock = Arc::new(ManualClock::new(10_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let slots = [("vm-a", MemberRole::Active), ("vm-b", MemberRole::Standby)];
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gate"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: slots
                .iter()
                .map(|(id, _)| BackendNodeConfig {
                    node_key: NodeKey::from(format!("claude_vm:{id}")),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::from(*id),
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                })
                .collect(),
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: slots
                    .iter()
                    .enumerate()
                    .map(|(i, (id, role))| PoolMemberConfig {
                        node_key: NodeKey::from(format!("claude_vm:{id}")),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::from(*id),
                        enabled: true,
                        member_role: *role,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: (i + 1) as i32,
                    })
                    .collect(),
                // Short, so requests that find every slot parked give up quickly.
                queue_wait_ms: 10,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let fleet = Arc::new(SlotFleet(
        [("vm-a", &a_url, "a"), ("vm-b", &b_url, "b")]
            .into_iter()
            .map(|(id, url, n)| gateway_store::VmRuntimeRecord {
                vm_id: CompactString::from(id),
                node_key: CompactString::from(format!("claude_vm:{id}")),
                account_id: Some(CompactString::from(format!(
                    "11111111-1111-4111-8111-00000000000{n}"
                ))),
                dataplane: CompactString::const_new("http_mock"),
                proxy_url: Some(url.clone()),
                persona_preset: Some("official_full".to_owned()),
                ..Default::default()
            })
            .collect(),
        routing,
    ));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet,
            Arc::new(SlotLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    (runner, clock)
}

/// CRAG's local-gate 429 takes the whole slot out until the gate lifts, so other models move to
/// another slot without being penalised; a real upstream Fable 429 still cools only Fable.
pub(super) async fn execute_unified_crag_local_gate_429_parks_the_slot_and_switches_in_request() {
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

    const OK: u16 = 200;
    const LOCAL_GATE: u16 = 1;
    const UPSTREAM_429: u16 = 429;

    async fn slot(
        mode: Arc<AtomicU16>,
        hits: Arc<AtomicUsize>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        spawn_qa_mock_server(move |_req| {
            hits.fetch_add(1, Ordering::SeqCst);
            let mode = mode.load(Ordering::SeqCst);
            async move {
                let (status, retry_after, body) = match mode {
                    LOCAL_GATE => (
                        429,
                        Some("120"),
                        r#"{"type":"error","error":{"type":"rate_limit_error","message":"principal upstream rate limit active; retry after 120s","details":{"retry_after_sec":120,"error_scope":"principal_cooldown","cooldown_source":"crag_local_gate","cooldown_remaining_sec":120}}}"#,
                    ),
                    UPSTREAM_429 => (
                        429,
                        Some("30"),
                        r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
                    ),
                    _ => (
                        200,
                        None,
                        concat!(
                            "event: message_start\n",
                            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ok\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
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
                        ),
                    ),
                };
                let mut builder = http::Response::builder()
                    .status(status)
                    .header(
                        "content-type",
                        if status == 200 {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    );
                if let Some(secs) = retry_after {
                    builder = builder.header("retry-after", secs);
                }
                builder
                    .body(http_body_util::Full::new(Bytes::from(body)))
                    .unwrap()
            }
        })
        .await
    }

    let a_mode = Arc::new(AtomicU16::new(OK));
    let b_mode = Arc::new(AtomicU16::new(OK));
    let a_hits = Arc::new(AtomicUsize::new(0));
    let b_hits = Arc::new(AtomicUsize::new(0));
    let (a_url, a_srv) = slot(Arc::clone(&a_mode), Arc::clone(&a_hits)).await;
    let (b_url, b_srv) = slot(Arc::clone(&b_mode), Arc::clone(&b_hits)).await;
    let hits = || (a_hits.load(Ordering::SeqCst), b_hits.load(Ordering::SeqCst));

    let (runner, clock) = claude_slot_pair(
        a_url,
        b_url,
        json!({ "failover": { "max_account_switches": 1 } }),
    );
    let engine = runner.engine();
    let sent = AtomicUsize::new(0);
    let send = async |session: &'static str, model: &str| {
        let n = sent.fetch_add(1, Ordering::SeqCst);
        let ctx = UnifiedRequestContext {
            request_id: CompactString::from(format!("req-gate-{n}")),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::from_iter([(
                http::header::HeaderName::from_static("x-session-id"),
                http::HeaderValue::from_static(session),
            )]),
            raw_body: Bytes::from(
                json!({
                    "model": model,
                    "stream": true,
                    "max_tokens": 16,
                    "messages": [{ "role": "user", "content": session }],
                    "metadata": { "user_id": session }
                })
                .to_string(),
            ),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-gate"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        };
        // Status and Retry-After, either rendered or still as the scheduler's error.
        match runner.execute_unified(ctx).await {
            Ok(UnifiedExecutionOutcome::Immediate(resp)) => (
                resp.status.as_u16(),
                resp.headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok()),
            ),
            Ok(UnifiedExecutionOutcome::Stream(mut stream)) => {
                while stream.body_rx.recv().await.is_some() {}
                (stream.status.as_u16(), None)
            }
            Err(GatewayError::Schedule(err)) => (err.http_status_code(), err.retry_after_sec()),
            other => panic!("expected a reply or a scheduler refusal, got {other:?}"),
        }
    };
    let slot_a = || {
        engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key.as_str() == "claude_vm:vm-a")
            .expect("slot a present")
    };
    let ok = (200, None);
    let sticky = "550e8400-e29b-41d4-a716-4466554400a1";
    let sibling = "550e8400-e29b-41d4-a716-4466554400a4";
    let second = "550e8400-e29b-41d4-a716-4466554400a2";
    let third = "550e8400-e29b-41d4-a716-4466554400a3";

    assert_eq!(send(sticky, "claude-sonnet-4-6").await, ok);
    assert_eq!(send(sibling, "claude-sonnet-4-6").await, ok);
    assert_eq!(hits(), (2, 0));

    // The pinned slot's gate closes: the same request is answered by the other slot.
    a_mode.store(LOCAL_GATE, Ordering::SeqCst);
    assert_eq!(send(sticky, "claude-opus-5-5").await, ok);
    assert_eq!(hits(), (3, 1));
    let parked = slot_a();
    assert!(parked.restricted);
    assert_eq!(parked.restriction_until_ms, Some(130_000));
    assert_eq!(parked.active_model_cooldowns, 0);
    assert_eq!(parked.node_cooldown_until_ms, 0);
    assert_eq!(parked.sink_seq, 0);
    assert_eq!(parked.consecutive_failures, 0);

    // No further request reaches the parked slot, although it would answer now.
    // Sessions pinned to it, and new ones, go straight to the other slot.
    a_mode.store(OK, Ordering::SeqCst);
    for (session, b_total) in [(sticky, 2), (sibling, 3), (second, 4)] {
        assert_eq!(send(session, "claude-opus-5-5").await, ok);
        assert_eq!(hits(), (3, b_total));
    }

    // Both slots parked: the client gets a 429 and no slot is tried again.
    clock.advance_ms(20_000);
    b_mode.store(LOCAL_GATE, Ordering::SeqCst);
    // The request that discovers b's gate has nowhere left to go. The client-facing Retry-After
    // keeps the existing 60s ceiling for pool-busy replies.
    assert_eq!(send(second, "claude-sonnet-4-6").await, (429, Some(60)));
    assert_eq!(hits(), (3, 5));
    // Later requests are refused without touching a slot. The scheduler error carries the nearest
    // expiry; the HTTP layer renders it as the same pool-busy 429.
    assert_eq!(send(third, "claude-sonnet-4-6").await, (503, Some(100)));
    assert_eq!(hits(), (3, 5));
    b_mode.store(OK, Ordering::SeqCst);

    // At expiry the slot serves again, and the session goes back to it.
    clock.advance_ms(100_000);
    assert_eq!(send(sticky, "claude-opus-5-5").await, ok);
    assert_eq!(hits(), (4, 5));
    assert!(!slot_a().restricted);

    clock.advance_ms(20_000);
    a_mode.store(UPSTREAM_429, Ordering::SeqCst);
    assert_eq!(send(third, "claude-fable-5-2").await, ok);
    assert_eq!(hits(), (5, 6));
    let cooled = slot_a();
    assert_eq!(cooled.node_cooldown_until_ms, 0);
    assert!(
        !cooled.model_cooldowns.is_empty()
            && cooled
                .model_cooldowns
                .iter()
                .all(|m| format!("{m:?}").contains("fable")),
        "only Fable may cool: {:?}",
        cooled.model_cooldowns
    );
    // The Fable-only cooldown still leaves slot a serving Opus: it takes over when b refuses.
    a_mode.store(OK, Ordering::SeqCst);
    b_mode.store(UPSTREAM_429, Ordering::SeqCst);
    assert_eq!(send(second, "claude-opus-5-5").await, ok);
    assert_eq!(hits(), (6, 7));

    a_srv.abort();
    b_srv.abort();
}

/// Two policy refusals within ten minutes pause the whole account only when
/// `failover.refusal_account_cooldown` is on.
pub(super) async fn upstream_refusals_pause_the_account_only_when_switched_on() {
    use super::thinking_signature_repair::{
        build_single_anthropic_runner, exec_anthropic_json_or_sse,
    };
    for (routing, paused) in [
        (json!({}), false),
        (
            json!({ "failover": { "refusal_account_cooldown": false } }),
            false,
        ),
        (
            json!({ "failover": { "refusal_account_cooldown": true } }),
            true,
        ),
    ] {
        let (base_url, server) = spawn_qa_mock_server(|_req| async {
            http::Response::builder()
                .status(400)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from_static(
                    br#"{"type":"error","error":{"type":"invalid_request_error","message":"This request violates our usage policy."}}"#,
                )))
                .unwrap()
        })
        .await;
        let runner = build_single_anthropic_runner(&base_url, None, routing.clone());
        for n in 1..=2 {
            let (status, _) = exec_anthropic_json_or_sse(
                &runner,
                &format!("req-refusal-cooldown-{n}"),
                json!({
                    "model": "claude-sonnet-4-6",
                    "stream": false,
                    "max_tokens": 64,
                    "messages": [{ "role": "user", "content": "Hello" }]
                }),
            )
            .await;
            assert_eq!(status, 400, "{routing}");
        }
        let node = runner.engine().live_snapshot().nodes.remove(0);
        assert_eq!(
            node.node_cooldown_reason.as_deref() == Some("refusal_protective_cooldown"),
            paused,
            "{routing}: {:?}",
            node.node_cooldown_reason
        );
        server.abort();
    }
}
