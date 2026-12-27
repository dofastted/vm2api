//! `failover.signature_repair` against the wording Anthropic really sends.
//! <https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting>

use super::super::*;
use super::support::{
    QaAllowAllGate, QaTestAuthStore, QaTestFleetStore, QaTestLogSink, make_qa_endpoint,
    spawn_qa_mock_server,
};

const OFFICIAL: &str = "messages.1.content.0: Invalid `signature` in `thinking` block";

fn error_body(message: &str) -> String {
    json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": message },
        "request_id": "req_test"
    })
    .to_string()
}

#[test]
fn official_signature_400_is_recognized_with_and_without_backticks() {
    for message in [
        OFFICIAL,
        "messages.1.content.0: Invalid signature in thinking block",
    ] {
        assert!(
            is_invalid_thinking_signature_400(StatusCode::BAD_REQUEST, &error_body(message)),
            "{message}"
        );
    }
}

#[test]
fn other_thinking_400s_are_not_signature_faults() {
    for message in [
        "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a \
         different conversation. Remove the block, or set \
         `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\".",
        "messages.1.content.0: `thinking` or `redacted_thinking` blocks in the latest assistant \
         message cannot be modified. These blocks must remain as they were in the original \
         response.",
        "messages.1.content.0.thinking.signature: Field required",
    ] {
        assert!(
            !is_invalid_thinking_signature_400(StatusCode::BAD_REQUEST, &error_body(message)),
            "{message}"
        );
    }
}

/// The risk classifier's `thinking_history_broken` blocks the session for 10 minutes even with
/// repair off, so it must keep passing the official wording through. The gateway hands it the raw
/// body on the HTTP path and the bare message on the stream path.
#[test]
fn official_signature_400_does_not_block_the_session() {
    for text in [OFFICIAL.to_owned(), error_body(OFFICIAL)] {
        let verdict =
            classify_upstream_400_error(400, Some("invalid_request_error"), &text, None).unwrap();
        assert!(!verdict.block_session, "{}", verdict.category);
    }
}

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

/// One Anthropic API endpoint that answers [`OFFICIAL`] to every request carrying a signature
/// (to every request at all with `reject_always`). Returns the client status and the bodies the
/// upstream received.
async fn run_with_preserve(
    preserve_override: Option<bool>,
    repair: bool,
    reject_always: bool,
) -> (u16, Vec<String>) {
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_srv = Arc::clone(&seen);
    let (base_url, server) = spawn_qa_mock_server(move |req| {
        let seen = Arc::clone(&seen_srv);
        async move {
            let body = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            let body = String::from_utf8_lossy(&body).into_owned();
            let rejected = reject_always || body.contains("\"signature\"");
            seen.lock().unwrap().push(body);
            let (status, reply) = if rejected {
                (400, error_body(OFFICIAL))
            } else {
                let ok = json!({
                    "id": "msg_sig", "type": "message", "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{ "type": "text", "text": "ok" }],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 1, "output_tokens": 1 }
                });
                (200, ok.to_string())
            };
            http::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(reply)))
                .unwrap()
        }
    })
    .await;

    let engine = Arc::new(scheduler_core::SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    let node: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "api_endpoint:sig", "node_type": "api_endpoint", "node_id": "sig",
        "provider": "anthropic", "protocol": "anthropic", "enabled": true,
        "weight_tier": 5, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
    }))
    .unwrap();
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-sig"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![node],
            pools: vec![scheduler_proto::PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![scheduler_proto::PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:sig"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("sig"),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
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
    let mut routing = json!({
        "failover": { "signature_repair": repair },
        "anthropic": { "official_cc_passthrough_enabled": false }
    });
    if let Some(preserve) = preserve_override {
        routing["compatibility"] = json!({ "preserve_thinking_signatures": preserve });
    }
    let fleet = Arc::new(QaTestFleetStore {
        routing,
        endpoints: vec![make_qa_endpoint("sig", &base_url, "anthropic", true)],
    });
    let runner = FailoverRunner::new(
        engine,
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(AllowLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let request = json!({
        "model": "claude-sonnet-4-6", "max_tokens": 2048,
        "thinking": { "type": "enabled", "budget_tokens": 1024 },
        "messages": [
            { "role": "user", "content": "hello" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "PLAN-MARK",
                  "signature": "sig_from_another_account_0123456789" },
                { "type": "text", "text": "ANSWER-MARK" }
            ]},
            { "role": "user", "content": "continue" }
        ]
    });
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::from(format!(
                "req-sig-{preserve_override:?}-{repair}-{reject_always}"
            )),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(request.to_string()),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-sig"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await;
    server.abort();
    let Ok(UnifiedExecutionOutcome::Immediate(response)) = outcome else {
        panic!("expected an immediate response");
    };
    let bodies = seen.lock().unwrap().clone();
    (response.status.as_u16(), bodies)
}

async fn run(repair: bool, reject_always: bool) -> (u16, Vec<String>) {
    run_with_preserve(Some(true), repair, reject_always).await
}

/// Two Anthropic API endpoints where primary (`sig-a`, higher weight) fails with 503 to trigger
/// slot-switch failover onto backup (`sig-b`), which rejects any body carrying `"signature"` with
/// [`OFFICIAL`]. Returns `(status, bodies_seen_by_a, bodies_seen_by_b)`.
async fn run_failover_switch(
    preserve_inbound: Option<bool>,
    preserve_on_switch: Option<bool>,
    repair: bool,
) -> (u16, Vec<String>, Vec<String>) {
    let seen_a: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_a_srv = Arc::clone(&seen_a);
    let (url_a, srv_a) = spawn_qa_mock_server(move |req| {
        let seen_a = Arc::clone(&seen_a_srv);
        async move {
            let body = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            seen_a
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).into_owned());
            http::Response::builder()
                .status(503)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#,
                )))
                .unwrap()
        }
    })
    .await;

    let seen_b: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_b_srv = Arc::clone(&seen_b);
    let (url_b, srv_b) = spawn_qa_mock_server(move |req| {
        let seen_b = Arc::clone(&seen_b_srv);
        async move {
            let body = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            let body = String::from_utf8_lossy(&body).into_owned();
            let rejected = body.contains("\"signature\"");
            seen_b.lock().unwrap().push(body);
            let (status, reply) = if rejected {
                (400, error_body(OFFICIAL))
            } else {
                let ok = json!({
                    "id": "msg_sig_b", "type": "message", "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{ "type": "text", "text": "ok-b" }],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 1, "output_tokens": 1 }
                });
                (200, ok.to_string())
            };
            http::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(reply)))
                .unwrap()
        }
    })
    .await;

    let engine = Arc::new(scheduler_core::SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    let node_a: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "api_endpoint:sig-a", "node_type": "api_endpoint", "node_id": "sig-a",
        "provider": "anthropic", "protocol": "anthropic", "enabled": true,
        "weight_tier": 10, "sub_weight": 100, "capacity": { "max_concurrency": 4 }
    }))
    .unwrap();
    let node_b: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "api_endpoint:sig-b", "node_type": "api_endpoint", "node_id": "sig-b",
        "provider": "anthropic", "protocol": "anthropic", "enabled": true,
        "weight_tier": 1, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
    }))
    .unwrap();
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-sig-sw"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![node_a, node_b],
            pools: vec![scheduler_proto::PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![
                    scheduler_proto::PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:sig-a"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("sig-a"),
                        enabled: true,
                        member_role: scheduler_proto::MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    scheduler_proto::PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:sig-b"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("sig-b"),
                        enabled: true,
                        member_role: scheduler_proto::MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let mut compat = serde_json::Map::new();
    if let Some(v) = preserve_inbound {
        compat.insert("preserve_thinking_signatures".into(), json!(v));
    }
    if let Some(v) = preserve_on_switch {
        compat.insert("preserve_thinking_signatures_on_switch".into(), json!(v));
    }
    let fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "compatibility": Value::Object(compat),
            "failover": {
                "signature_repair": repair,
                "max_same_account_retries": 0,
                "max_account_switches": 2,
                "max_accounts_per_request": 2
            },
            "anthropic": { "official_cc_passthrough_enabled": false }
        }),
        endpoints: vec![
            make_qa_endpoint("sig-a", &url_a, "anthropic", true),
            make_qa_endpoint("sig-b", &url_b, "anthropic", true),
        ],
    });
    let runner = FailoverRunner::new(
        engine,
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(AllowLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let request = json!({
        "model": "claude-sonnet-4-6", "max_tokens": 2048,
        "thinking": { "type": "enabled", "budget_tokens": 1024 },
        "messages": [
            { "role": "user", "content": "hello" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "PLAN-MARK",
                  "signature": "sig_from_slot_a_0123456789" },
                { "type": "text", "text": "ANSWER-MARK" }
            ]},
            { "role": "user", "content": "continue" }
        ]
    });
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::from(format!(
                "req-sig-sw-{preserve_inbound:?}-{preserve_on_switch:?}-{repair}"
            )),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(request.to_string()),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-sig-sw"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await;
    srv_a.abort();
    srv_b.abort();
    let Ok(UnifiedExecutionOutcome::Immediate(response)) = outcome else {
        panic!("expected an immediate response");
    };
    let a = seen_a.lock().unwrap().clone();
    let b = seen_b.lock().unwrap().clone();
    (response.status.as_u16(), a, b)
}

fn has_old_thinking(body: &str) -> bool {
    body.contains("\"signature\"") || body.contains("PLAN-MARK")
}

#[tokio::test]
async fn signature_repair_retries_without_old_thinking() {
    let (status, bodies) = run(true, false).await;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].contains("\"signature\"") && bodies[0].contains("PLAN-MARK"));
    assert!(!has_old_thinking(&bodies[1]), "{}", bodies[1]);
    assert!(bodies[1].contains("ANSWER-MARK"));
    assert_eq!(status, 200);
}

#[tokio::test]
async fn signature_repair_defaults_to_stripping_when_key_omitted_and_respects_explicit_true() {
    let (status, bodies) = run_with_preserve(None, true, false).await;
    assert_eq!(bodies.len(), 1);
    assert!(!has_old_thinking(&bodies[0]), "{}", bodies[0]);
    assert_eq!(status, 200);

    let (status_on, bodies_on) = run_with_preserve(Some(true), true, false).await;
    assert_eq!(bodies_on.len(), 2);
    assert!(bodies_on[0].contains("\"signature\"") && bodies_on[0].contains("PLAN-MARK"));
    assert!(!has_old_thinking(&bodies_on[1]), "{}", bodies_on[1]);
    assert_eq!(status_on, 200);
}

#[tokio::test]
async fn slot_switch_signature_policy_is_independent_across_all_four_combinations() {
    // 1. Default omitted (`inbound = false, on_switch = false`): both primary and backup strip
    //    pre-dispatch so backup succeeds with 200 even with `signature_repair = false`.
    let (status, a, b) = run_failover_switch(None, None, false).await;
    assert_eq!(status, 200);
    assert_eq!(a.len(), 1);
    assert!(!has_old_thinking(&a[0]), "{}", a[0]);
    assert_eq!(b.len(), 1);
    assert!(!has_old_thinking(&b[0]), "{}", b[0]);

    // 1b. Explicit (`inbound = true, on_switch = false`): primary preserves, switch strips
    //     pre-dispatch so backup succeeds with 200 even with `signature_repair = false`.
    let (status, a, b) = run_failover_switch(Some(true), Some(false), false).await;
    assert_eq!(status, 200);
    assert_eq!(a.len(), 1);
    assert!(a[0].contains("\"signature\"") && a[0].contains("PLAN-MARK"));
    assert_eq!(b.len(), 1);
    assert!(!has_old_thinking(&b[0]), "{}", b[0]);

    // 2. (`inbound = true, on_switch = true`, `repair = false`): both preserve -> backup returns 400.
    let (status, a, b) = run_failover_switch(Some(true), Some(true), false).await;
    assert_eq!(status, 400);
    assert_eq!(a.len(), 1);
    assert!(a[0].contains("\"signature\""));
    assert_eq!(b.len(), 1);
    assert!(b[0].contains("\"signature\""));

    // 3. (`inbound = true, on_switch = true`, `repair = true`): backup hop 1 preserves, hop 2 strips -> 200.
    let (status, a, b) = run_failover_switch(Some(true), Some(true), true).await;
    assert_eq!(status, 200);
    assert_eq!(a.len(), 1);
    assert!(a[0].contains("\"signature\""));
    assert_eq!(b.len(), 2);
    assert!(b[0].contains("\"signature\""));
    assert!(!has_old_thinking(&b[1]), "{}", b[1]);

    // 4. (`inbound = false, on_switch = false`, `repair = false`): both primary and backup strip -> 200.
    let (status, a, b) = run_failover_switch(Some(false), Some(false), false).await;
    assert_eq!(status, 200);
    assert_eq!(a.len(), 1);
    assert!(!has_old_thinking(&a[0]), "{}", a[0]);
    assert_eq!(b.len(), 1);
    assert!(!has_old_thinking(&b[0]), "{}", b[0]);

    // 5. (`inbound = false, on_switch = true`, `repair = true`): primary strips, backup preserves on hop 1
    //    and `signature_repair` still recovers on hop 2 -> 200.
    let (status, a, b) = run_failover_switch(Some(false), Some(true), true).await;
    assert_eq!(status, 200);
    assert_eq!(a.len(), 1);
    assert!(!has_old_thinking(&a[0]), "{}", a[0]);
    assert_eq!(b.len(), 2);
    assert!(b[0].contains("\"signature\""));
    assert!(!has_old_thinking(&b[1]), "{}", b[1]);
}

#[tokio::test]
async fn signature_repair_retries_only_once() {
    let (status, bodies) = run(true, true).await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(status, 400);
}

#[tokio::test]
async fn signature_repair_off_does_not_retry() {
    let (status, bodies) = run(false, false).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(status, 400);
}

fn extract_wire_thinking_signatures(body: &str) -> Vec<String> {
    let val: Value = serde_json::from_str(body).unwrap();
    let mut out = Vec::new();
    if let Some(messages) = val.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("thinking")
                        && let Some(sig) = block.get("signature").and_then(Value::as_str)
                    {
                        out.push(sig.to_owned());
                    }
                }
            }
        }
    }
    out
}

#[tokio::test]
async fn thinking_signature_pool_replaces_every_inbound_anthropic_request_end_to_end() {
    let pool = vec![
        "EpMCCosBCBAYAipA_E2E_POOL_1".to_owned(),
        "EvUCCosBCBAYAipA_E2E_POOL_2".to_owned(),
        "EswECosBCBAYAipA_E2E_POOL_3".to_owned(),
    ];
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_srv = Arc::clone(&seen);
    let reject_pool_sig: Arc<std::sync::atomic::AtomicBool> =
        Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reject_srv = Arc::clone(&reject_pool_sig);
    let (base_url, server) = spawn_qa_mock_server(move |req| {
        let seen = Arc::clone(&seen_srv);
        let reject = Arc::clone(&reject_srv);
        async move {
            let body = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            let body = String::from_utf8_lossy(&body).into_owned();
            let should_reject =
                reject.load(std::sync::atomic::Ordering::Relaxed) && body.contains("\"signature\"");
            seen.lock().unwrap().push(body);
            let (status, reply) = if should_reject {
                (400, error_body(OFFICIAL))
            } else {
                (
                    200,
                    json!({
                        "id": "msg_pool", "type": "message", "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{ "type": "text", "text": "ok" }],
                        "stop_reason": "end_turn",
                        "usage": { "input_tokens": 1, "output_tokens": 1 }
                    })
                    .to_string(),
                )
            };
            http::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(reply)))
                .unwrap()
        }
    })
    .await;

    let engine = Arc::new(scheduler_core::SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    let node: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "api_endpoint:pool", "node_type": "api_endpoint", "node_id": "pool",
        "provider": "anthropic", "protocol": "anthropic", "enabled": true,
        "weight_tier": 5, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
    }))
    .unwrap();
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-pool"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![node],
            pools: vec![scheduler_proto::PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![scheduler_proto::PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:pool"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("pool"),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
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
    let routing = json!({
        "failover": { "signature_repair": true },
        "compatibility": { "preserve_thinking_signatures": false },
        "anthropic": {
            "official_cc_passthrough_enabled": false,
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": pool
            }
        }
    });
    let fleet = Arc::new(QaTestFleetStore {
        routing,
        endpoints: vec![make_qa_endpoint("pool", &base_url, "anthropic", true)],
    });
    let runner = FailoverRunner::new(
        engine,
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(AllowLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );

    let send = |id: &str, body: Value| {
        let runner = &runner;
        let req_id = CompactString::from(id);
        async move {
            let outcome = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: req_id,
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from(body.to_string()),
                    api_key: ApiKeyAuthRecord {
                        id: CompactString::const_new("ak-pool"),
                        status: CompactString::const_new("active"),
                        tier_policy: Some(json!({ "category": "api" })),
                        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                        ..Default::default()
                    },
                    client_ip: None,
                    device_id: None,
                })
                .await;
            let Ok(UnifiedExecutionOutcome::Immediate(resp)) = outcome else {
                panic!("expected immediate response");
            };
            resp.status.as_u16()
        }
    };

    // 1. First request without thinking block -> MUST NOT add any thinking block or signature.
    let s1 = send(
        "req-pool-t1",
        json!({
            "model": "claude-sonnet-4-6", "max_tokens": 2048,
            "thinking": { "type": "enabled", "budget_tokens": 1024 },
            "messages": [{ "role": "user", "content": "hello turn 1" }]
        }),
    )
    .await;
    assert_eq!(s1, 200);
    {
        let bodies = seen.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(extract_wire_thinking_signatures(&bodies[0]).is_empty());
        assert!(!has_old_thinking(&bodies[0]));
    }

    // 2. Second request with 2 tampered/inbound thinking signatures -> BOTH replaced from pool!
    let s2 = send(
        "req-pool-t2",
        json!({
            "model": "claude-sonnet-4-6", "max_tokens": 2048,
            "thinking": { "type": "enabled", "budget_tokens": 1024 },
            "messages": [
                { "role": "user", "content": "turn 1" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "PLAN-1", "signature": "TAMPERED_INBOUND_1" },
                    { "type": "text", "text": "ans 1" }
                ]},
                { "role": "user", "content": "turn 2" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "PLAN-2", "signature": "TAMPERED_INBOUND_2" },
                    { "type": "text", "text": "ans 2" }
                ]},
                { "role": "user", "content": "turn 3" }
            ]
        }),
    )
    .await;
    assert_eq!(s2, 200);
    {
        let bodies = seen.lock().unwrap();
        let sigs = extract_wire_thinking_signatures(&bodies[1]);
        assert_eq!(sigs.len(), 2, "{}", bodies[1]);
        assert_ne!(
            sigs[0], sigs[1],
            "two signatures should draw distinct pool entries"
        );
        for sig in &sigs {
            assert!(pool.contains(sig), "unexpected sig {sig}");
            assert!(!sig.starts_with("TAMPERED_INBOUND_"));
        }
    }

    // 3. When upstream rejects the pool signature with official 400 and `signature_repair = true`,
    //    retry once with replacement disabled and signatures stripped -> 200.
    reject_pool_sig.store(true, std::sync::atomic::Ordering::Relaxed);
    let before = seen.lock().unwrap().len();
    let s3 = send(
        "req-pool-t3-repair",
        json!({
            "model": "claude-sonnet-4-6", "max_tokens": 2048,
            "thinking": { "type": "enabled", "budget_tokens": 1024 },
            "messages": [
                { "role": "user", "content": "hello" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "PLAN-MARK", "signature": "INBOUND_SIG_X" },
                    { "type": "text", "text": "ANSWER-MARK" }
                ]},
                { "role": "user", "content": "continue" }
            ]
        }),
    )
    .await;
    server.abort();
    assert_eq!(s3, 200);
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), before + 2);
    let first_attempt_sigs = extract_wire_thinking_signatures(&bodies[before]);
    assert_eq!(first_attempt_sigs.len(), 1);
    assert!(pool.contains(&first_attempt_sigs[0]));
    assert!(
        extract_wire_thinking_signatures(&bodies[before + 1]).is_empty(),
        "signature_repair retry must strip signatures instead of re-injecting from pool"
    );
}

#[test]
fn prefix_cache_re_randomizes_thinking_signatures_on_every_inbound_request() {
    let pool = vec![
        "EpMCCosBCBAYAipA_CACHE_POOL_1".to_owned(),
        "EvUCCosBCBAYAipA_CACHE_POOL_2".to_owned(),
        "EswECosBCBAYAipA_CACHE_POOL_3".to_owned(),
    ];
    let routing = json!({
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": pool
            }
        }
    });
    let cfg = AnthropicSanitizerConfig::from_routing_json(&routing);
    let cache = std::sync::Mutex::new(gateway_proto::SanitizerPrefixCache::default());
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-cache-sig");
    ctx.account_id = "acct-cache-sig".into();

    let make_req = |extra_turn: bool| {
        let mut req = NormalizedFlatRequest::new(gateway_ir::RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.items.push(FlatItem::user_text(0, "turn 1"));
        req.items.push(FlatItem {
            block: FlatBlock::Thinking {
                text: Some("thought 1".to_owned()),
                signature: Some(gateway_ir::VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "CLIENT_SIG_TURN_1",
                )),
                sealed: None,
            },
            readonly_protected: true,
            ..FlatItem::assistant_text(1, "")
        });
        req.items.push(FlatItem::assistant_text(1, "reply 1"));
        req.items.push(FlatItem::user_text(2, "turn 2"));
        if extra_turn {
            req.items.push(FlatItem {
                block: FlatBlock::Thinking {
                    text: Some("thought 2".to_owned()),
                    signature: Some(gateway_ir::VendorSignature::new(
                        VendorProto::Anthropic,
                        None,
                        "CLIENT_SIG_TURN_2",
                    )),
                    sealed: None,
                },
                readonly_protected: true,
                ..FlatItem::assistant_text(3, "")
            });
            req.items.push(FlatItem::assistant_text(3, "reply 2"));
            req.items.push(FlatItem::user_text(4, "turn 3"));
        }
        Arc::new(req)
    };

    // Prime and commit prefix cache on Turn 2.
    let mut draft_t2 = AttemptDraft::from_shared(make_req(false));
    let mut pending = run_sanitizer_with_prefix_cache(
        &cache,
        TargetChannel::CcNativeCrag,
        &mut draft_t2,
        &ctx,
        &cfg,
        &GeminiWafConfig::default(),
        "ak-cache-sig",
        Some("sess-cache-sig"),
        1_000,
    )
    .unwrap()
    .expect("prefix cache commit");
    assert!(
        cache
            .lock()
            .unwrap()
            .confirm_for_channel(pending.0, &mut pending.1, 1_000, None)
    );

    // Run 30 Turn-3 requests hitting the committed prefix cache for Turn 1..2; the cached Turn-1
    // thinking signature MUST be freshly randomized across requests instead of frozen to Turn 2's pick.
    let shared_t3 = make_req(true);
    let mut seen_turn1_sigs = std::collections::HashSet::new();
    for i in 0..30u64 {
        let mut draft_t3 = AttemptDraft::from_shared(Arc::clone(&shared_t3));
        let _ = run_sanitizer_with_prefix_cache(
            &cache,
            TargetChannel::CcNativeCrag,
            &mut draft_t3,
            &ctx,
            &cfg,
            &GeminiWafConfig::default(),
            "ak-cache-sig",
            Some("sess-cache-sig"),
            2_000 + i,
        )
        .unwrap();
        let sigs: Vec<String> = draft_t3
            .items()
            .iter()
            .filter_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(sig),
                    ..
                } => Some(sig.raw_signature.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(sigs.len(), 2);
        assert!(pool.contains(&sigs[0]));
        assert!(pool.contains(&sigs[1]));
        assert_ne!(sigs[0], sigs[1]);
        if i == 0 {
            let built = gateway_platform::cc_native::CcNativeBuilder::new()
                .fill(&draft_t3, &ctx)
                .unwrap();
            let wire_json = serde_json::to_string(&built.payload).unwrap();
            let wire_sigs = extract_wire_thinking_signatures(&wire_json);
            assert_eq!(
                wire_sigs, sigs,
                "CcNativeBuilder wire payload must carry the exact replaced pool signatures"
            );
        }
        seen_turn1_sigs.insert(sigs[0].clone());
    }
    assert!(
        seen_turn1_sigs.len() >= 2,
        "prefix-cached turn 1 signature must be re-randomized on every inbound request, saw {seen_turn1_sigs:?}"
    );

    // Verify diff-only Passthrough: an unchanged >512 KiB assistant turn with a thinking signature
    // MUST stay a lightweight Passthrough record (0 oversized_skips) rather than copying the whole
    // turn as an Override just because its signature is replaced per request.
    let big_body = "x".repeat(600 * 1024);
    let make_big_req = |extra_turn: bool| {
        let mut req = NormalizedFlatRequest::new(gateway_ir::RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.items.push(FlatItem::user_text(0, "turn 1"));
        req.items.push(FlatItem {
            block: FlatBlock::Thinking {
                text: Some("big thought".to_owned()),
                signature: Some(gateway_ir::VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "CLIENT_BIG_TURN_1",
                )),
                sealed: None,
            },
            readonly_protected: true,
            ..FlatItem::assistant_text(1, "")
        });
        req.items
            .push(FlatItem::assistant_text(1, big_body.clone()));
        req.items.push(FlatItem::user_text(2, "turn 2"));
        if extra_turn {
            req.items.push(FlatItem::assistant_text(3, "ok"));
            req.items.push(FlatItem::user_text(4, "turn 3"));
        }
        Arc::new(req)
    };
    let big_cache = std::sync::Mutex::new(gateway_proto::SanitizerPrefixCache::default());
    let mut big_d2 = AttemptDraft::from_shared(make_big_req(false));
    let mut big_pending = run_sanitizer_with_prefix_cache(
        &big_cache,
        TargetChannel::CcNativeCrag,
        &mut big_d2,
        &ctx,
        &cfg,
        &GeminiWafConfig::default(),
        "ak-big",
        Some("sess-big"),
        5_000,
    )
    .unwrap()
    .expect("commit");
    assert!(big_cache.lock().unwrap().confirm_for_channel(
        big_pending.0,
        &mut big_pending.1,
        5_000,
        None
    ));
    assert_eq!(
        big_cache.lock().unwrap().stats().oversized_skips,
        0,
        "deferred signature replacement must keep unchanged >512KiB thinking turn as Passthrough"
    );
    let mut big_d3 = AttemptDraft::from_shared(make_big_req(true));
    let _ = run_sanitizer_with_prefix_cache(
        &big_cache,
        TargetChannel::CcNativeCrag,
        &mut big_d3,
        &ctx,
        &cfg,
        &GeminiWafConfig::default(),
        "ak-big",
        Some("sess-big"),
        6_000,
    )
    .unwrap();
    assert!(
        big_cache.lock().unwrap().stats().turns_reused >= 3,
        "prefix turns including >512KiB thinking turn must be reused on Turn 3"
    );
    let big_sig = big_d3
        .items()
        .iter()
        .find_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(s), ..
            } => Some(s.raw_signature.clone()),
            _ => None,
        })
        .expect("replaced sig on reused big turn");
    assert!(pool.contains(&big_sig));

    // Mid-session pool mutation under live cache: replacing pool entries must NEVER leak old entries.
    let pool_v2 = vec![
        "EpMCCosBCBAYAipA_POOL_V2_X".to_owned(),
        "EvUCCosBCBAYAipA_POOL_V2_Y".to_owned(),
    ];
    let cfg_v2 = AnthropicSanitizerConfig::from_routing_json(&json!({
        "anthropic": {
            "thinking_signature_pool": {
                "enabled": true,
                "signatures": pool_v2
            }
        }
    }));
    let mut draft_v2 = AttemptDraft::from_shared(Arc::clone(&shared_t3));
    let _ = run_sanitizer_with_prefix_cache(
        &cache,
        TargetChannel::CcNativeCrag,
        &mut draft_v2,
        &ctx,
        &cfg_v2,
        &GeminiWafConfig::default(),
        "ak-cache-sig",
        Some("sess-cache-sig"),
        7_000,
    )
    .unwrap();
    let v2_sigs: Vec<String> = draft_v2
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(sig),
                ..
            } => Some(sig.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(v2_sigs.len(), 2);
    assert!(
        v2_sigs.iter().all(|s| pool_v2.contains(s)),
        "mid-session pool mutation must only emit new pool entries, got {v2_sigs:?}"
    );

    // Mid-session disable (`enabled: true -> false`) under live cache: zero stale pool leakage.
    let cfg_disabled_preserve = AnthropicSanitizerConfig::from_routing_json(&json!({
        "compatibility": { "preserve_thinking_signatures": true },
        "anthropic": {
            "thinking_signature_pool": { "enabled": false, "signatures": pool_v2 }
        }
    }));
    let mut draft_off_keep = AttemptDraft::from_shared(Arc::clone(&shared_t3));
    let _ = run_sanitizer_with_prefix_cache(
        &cache,
        TargetChannel::CcNativeCrag,
        &mut draft_off_keep,
        &ctx,
        &cfg_disabled_preserve,
        &GeminiWafConfig::default(),
        "ak-cache-sig",
        Some("sess-cache-sig"),
        8_000,
    )
    .unwrap();
    let off_keep_sigs: Vec<String> = draft_off_keep
        .items()
        .iter()
        .filter_map(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(sig),
                ..
            } => Some(sig.raw_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        off_keep_sigs,
        vec!["CLIENT_SIG_TURN_1", "CLIENT_SIG_TURN_2"]
    );

    let cfg_disabled_strip = AnthropicSanitizerConfig::from_routing_json(&json!({
        "compatibility": { "preserve_thinking_signatures": false },
        "anthropic": {
            "thinking_signature_pool": { "enabled": false, "signatures": pool_v2 }
        }
    }));
    let mut draft_off_strip = AttemptDraft::from_shared(shared_t3);
    let _ = run_sanitizer_with_prefix_cache(
        &cache,
        TargetChannel::CcNativeCrag,
        &mut draft_off_strip,
        &ctx,
        &cfg_disabled_strip,
        &GeminiWafConfig::default(),
        "ak-cache-sig",
        Some("sess-cache-sig"),
        9_000,
    )
    .unwrap();
    assert!(
        !draft_off_strip.items().iter().any(|it| matches!(
            &it.block,
            FlatBlock::Thinking {
                signature: Some(_),
                ..
            }
        )),
        "disabling pool with preserve=false must strip all historical signatures"
    );
}

#[test]
fn anthropic_sanitizer_config_cache_reuses_snapshot_prevents_aba_and_refreshes_on_reload() {
    use crate::failover::AnthropicSanitizerConfigCache;
    use gateway_store::{FleetSnapshotStore, RoutingSnapshot, RuntimeViewConfig, RuntimeViewStore};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let cache = Arc::new(AnthropicSanitizerConfigCache::new());
    let parse_calls = Arc::new(AtomicUsize::new(0));
    let counting_parse = |raw: &Value| {
        parse_calls.fetch_add(1, Ordering::SeqCst);
        AnthropicSanitizerConfig::from_routing_json(raw)
    };

    // 1. Same Arc<RoutingSnapshot> (even with 2048 signatures) parses once and returns Arc::ptr_eq.
    let big_pool: Vec<String> = (0..2048)
        .map(|i| format!("EpMCCosBCBAYAipA_CACHE_BENCH_{i:04}"))
        .collect();
    let snap_big = Arc::new(RoutingSnapshot {
        version: 1,
        loaded_at_ms: 1000,
        raw: json!({
            "anthropic": {
                "thinking_signature_pool": { "enabled": true, "signatures": big_pool }
            }
        }),
    });
    let first = cache.get_or_parse_with(&snap_big, counting_parse);
    assert_eq!(parse_calls.load(Ordering::SeqCst), 1);
    assert_eq!(first.thinking_signature_pool.signatures.len(), 2048);
    for _ in 0..32 {
        let snap_clone = Arc::clone(&snap_big);
        let again = cache.get_or_parse_with(&snap_clone, counting_parse);
        assert!(
            Arc::ptr_eq(&first, &again),
            "cache hit must reuse the exact Arc<AnthropicSanitizerConfig> with zero copy"
        );
    }
    assert_eq!(parse_calls.load(Ordering::SeqCst), 1);

    // Concurrent multi-thread misses on a fresh snapshot still parse at most once.
    let snap_conc = Arc::new(RoutingSnapshot {
        version: 2,
        loaded_at_ms: 2000,
        raw: json!({
            "anthropic": {
                "thinking_signature_pool": { "enabled": true, "signatures": ["SIG_CONC_1"] }
            }
        }),
    });
    let conc_calls = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let cache = Arc::clone(&cache);
        let snap = Arc::clone(&snap_conc);
        let conc_calls = Arc::clone(&conc_calls);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            cache.get_or_parse_with(&snap, |raw| {
                conc_calls.fetch_add(1, Ordering::SeqCst);
                AnthropicSanitizerConfig::from_routing_json(raw)
            })
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(conc_calls.load(Ordering::SeqCst), 1);
    for cfg in &results[1..] {
        assert!(Arc::ptr_eq(&results[0], cfg));
    }
    drop(snap_big);
    drop(snap_conc);

    // 2. ABA immunity: dropping an old snapshot and allocating new ones (even with identical
    //    version=0, loaded_at_ms=0) must never return stale config, and dead Weaks are pruned.
    let aba_cache = AnthropicSanitizerConfigCache::new();
    for i in 0..64usize {
        let sig = format!("SIG_ABA_{i}");
        let snap = Arc::new(RoutingSnapshot {
            version: 0,
            loaded_at_ms: 0,
            raw: json!({
                "anthropic": {
                    "thinking_signature_pool": { "enabled": true, "signatures": [sig.clone()] }
                }
            }),
        });
        let cfg = aba_cache.get_or_parse(&snap);
        assert_eq!(cfg.thinking_signature_pool.signatures.as_ref(), &[sig]);
        assert_eq!(
            aba_cache.cached_len(),
            1,
            "previous dropped snapshot Weak must be pruned on miss"
        );
        // `snap` drops at end of loop iteration; next iteration allocates a brand-new Arc.
    }

    // 3. Bounded capacity when many snapshots are simultaneously live.
    let bounded_cache = AnthropicSanitizerConfigCache::new();
    let live_snaps: Vec<_> = (0..12usize)
        .map(|i| {
            Arc::new(RoutingSnapshot {
                version: i as u64,
                loaded_at_ms: 0,
                raw: json!({
                    "anthropic": {
                        "thinking_signature_pool": { "enabled": true, "signatures": [format!("SIG_LIVE_{i}")] }
                    }
                }),
            })
        })
        .collect();
    for snap in &live_snaps {
        let _ = bounded_cache.get_or_parse(snap);
    }
    assert!(bounded_cache.cached_len() <= 8);

    // 4. Real RuntimeViewStore hot reload immediately refreshes the cached config.
    let tmp = std::env::temp_dir().join(format!(
        "vm2-sig-cache-reload-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let config_dir = tmp.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let routing_path = config_dir.join("routing.json");
    let write_routing = |enabled: bool, sigs: &[&str]| {
        std::fs::write(
            &routing_path,
            serde_json::to_vec_pretty(&json!({
                "vendors": {
                    "anthropic": { "scheduler": { "strategy": "balanced" } },
                    "openai": { "scheduler": { "strategy": "balanced" } },
                    "google": { "scheduler": { "strategy": "balanced" } }
                },
                "anthropic": {
                    "thinking_signature_pool": {
                        "enabled": enabled,
                        "signatures": sigs
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
    };
    write_routing(true, &["SIG_RELOAD_V1_A", "SIG_RELOAD_V1_B"]);

    let store = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: tmp.clone(),
            routing_file: routing_path.clone(),
            enable_watcher: false,
            mtime_fallback_interval: Duration::ZERO,
        },
        None,
        None,
    )
    .unwrap();
    let rt_cache = AnthropicSanitizerConfigCache::new();
    let rt_parses = AtomicUsize::new(0);

    let snap_v1_a = store.routing_for_vendor(store.routing(), "anthropic");
    let snap_v1_b = store.routing_for_vendor(store.routing(), "anthropic");
    let cfg_v1_a = rt_cache.get_or_parse_with(&snap_v1_a, |raw| {
        rt_parses.fetch_add(1, Ordering::SeqCst);
        AnthropicSanitizerConfig::from_routing_json(raw)
    });
    let cfg_v1_b = rt_cache.get_or_parse_with(&snap_v1_b, |raw| {
        rt_parses.fetch_add(1, Ordering::SeqCst);
        AnthropicSanitizerConfig::from_routing_json(raw)
    });
    assert_eq!(rt_parses.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(&cfg_v1_a, &cfg_v1_b));
    assert!(cfg_v1_a.thinking_signature_pool.enabled);
    assert_eq!(
        cfg_v1_a.thinking_signature_pool.signatures.as_ref(),
        &["SIG_RELOAD_V1_A", "SIG_RELOAD_V1_B"]
    );
    drop(snap_v1_a);
    drop(snap_v1_b);

    write_routing(true, &["SIG_RELOAD_V2_C"]);
    store.reload_routing_now();
    let snap_v2 = store.routing_for_vendor(store.routing(), "anthropic");
    let cfg_v2 = rt_cache.get_or_parse_with(&snap_v2, |raw| {
        rt_parses.fetch_add(1, Ordering::SeqCst);
        AnthropicSanitizerConfig::from_routing_json(raw)
    });
    assert_eq!(rt_parses.load(Ordering::SeqCst), 2);
    assert!(!Arc::ptr_eq(&cfg_v1_a, &cfg_v2));
    assert_eq!(
        cfg_v2.thinking_signature_pool.signatures.as_ref(),
        &["SIG_RELOAD_V2_C"]
    );
    assert_eq!(rt_cache.cached_len(), 1);
    drop(snap_v2);

    write_routing(false, &["SIG_RELOAD_V2_C"]);
    store.reload_routing_now();
    let snap_v3 = store.routing_for_vendor(store.routing(), "anthropic");
    let cfg_v3 = rt_cache.get_or_parse_with(&snap_v3, |raw| {
        rt_parses.fetch_add(1, Ordering::SeqCst);
        AnthropicSanitizerConfig::from_routing_json(raw)
    });
    assert_eq!(rt_parses.load(Ordering::SeqCst), 3);
    assert!(!cfg_v3.thinking_signature_pool.enabled);
    assert_eq!(rt_cache.cached_len(), 1);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn failover_runner_skips_anthropic_cache_for_openai_and_hot_reloads_pool() {
    use gateway_store::{FleetSnapshotStore, RuntimeViewConfig, RuntimeViewStore};

    let seen: Arc<std::sync::Mutex<Vec<(String, String)>>> = Default::default();
    let seen_srv = Arc::clone(&seen);
    let (base_url, server) = spawn_qa_mock_server(move |req| {
        let seen = Arc::clone(&seen_srv);
        async move {
            let path = req.uri().path().to_owned();
            let body = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            let body_str = String::from_utf8_lossy(&body).into_owned();
            seen.lock().unwrap().push((path.clone(), body_str));
            let reply = if path.contains("chat/completions") {
                json!({
                    "id": "chatcmpl_1",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "gpt-4o",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": "oai ok" },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string()
            } else {
                json!({
                    "id": "msg_hot",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{ "type": "text", "text": "ant ok" }],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 1, "output_tokens": 1 }
                })
                .to_string()
            };
            http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(reply)))
                .unwrap()
        }
    })
    .await;

    let tmp = std::env::temp_dir().join(format!(
        "vm2-runner-hot-reload-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let config_dir = tmp.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let routing_path = config_dir.join("routing.json");
    let write_routing = |enabled: bool, sigs: &[&str]| {
        std::fs::write(
            &routing_path,
            serde_json::to_vec_pretty(&json!({
                "vendors": {
                    "anthropic": { "scheduler": { "strategy": "balanced" } },
                    "openai": { "scheduler": { "strategy": "balanced" } },
                    "google": { "scheduler": { "strategy": "balanced" } }
                },
                "codex": {
                    "enabled": true,
                    "protocols": {
                        "openai.chat": { "enabled": true, "mode": "native" }
                    }
                },
                "compatibility": { "preserve_thinking_signatures": true },
                "anthropic": {
                    "thinking_signature_pool": {
                        "enabled": enabled,
                        "signatures": sigs
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
    };
    write_routing(true, &["EpMCCos_HOT_V1_A", "EvUCCos_HOT_V1_B"]);

    let view = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: tmp.clone(),
            routing_file: routing_path.clone(),
            enable_watcher: false,
            mtime_fallback_interval: Duration::ZERO,
        },
        None,
        None,
    )
    .unwrap();

    struct HotReloadTestFleetStore {
        view: Arc<RuntimeViewStore>,
        endpoints: Vec<ApiEndpointRecord>,
    }
    impl FleetSnapshotStore for HotReloadTestFleetStore {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            self.view.routing()
        }
        fn routing_for_vendor(
            &self,
            snapshot: Arc<gateway_store::RoutingSnapshot>,
            vendor: &str,
        ) -> Arc<gateway_store::RoutingSnapshot> {
            self.view.routing_for_vendor(snapshot, vendor)
        }
        fn routing_file_path(&self) -> Option<std::path::PathBuf> {
            self.view.routing_file_path()
        }
        fn reload_routing_now(&self) {
            self.view.reload_routing_now();
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
            self.endpoints
                .iter()
                .find(|ep| ep.id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            self.endpoints.iter().cloned().map(Arc::new).collect()
        }
        fn read_token_cached(
            &self,
            path: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            self.view.read_token_cached(path)
        }
    }

    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(HotReloadTestFleetStore {
        view: Arc::clone(&view),
        endpoints: vec![
            make_qa_endpoint("ant", &base_url, "anthropic", true),
            make_qa_endpoint("oai", &base_url, "openai_chat", true),
        ],
    });

    let engine = Arc::new(scheduler_core::SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    let ant_node: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "api_endpoint:ant", "node_type": "api_endpoint", "node_id": "ant",
        "provider": "anthropic", "protocol": "anthropic", "enabled": true,
        "weight_tier": 5, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
    }))
    .unwrap();
    let oai_node: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "api_endpoint:oai", "node_type": "api_endpoint", "node_id": "oai",
        "provider": "openai", "protocol": "openai_chat", "enabled": true,
        "weight_tier": 5, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
    }))
    .unwrap();
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-hot"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![ant_node, oai_node],
            pools: vec![
                scheduler_proto::PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![scheduler_proto::PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:ant"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ant"),
                        enabled: true,
                        member_role: scheduler_proto::MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
                scheduler_proto::PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![scheduler_proto::PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:oai"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("oai"),
                        enabled: true,
                        member_role: scheduler_proto::MemberRole::Active,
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

    let runner = FailoverRunner::new(
        engine,
        Arc::new(QaTestAuthStore),
        Arc::clone(&fleet),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            tmp.clone(),
            Arc::clone(&fleet),
            Arc::new(AllowLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );

    // 1. OpenAI request must NOT parse or populate `anthropic_sanitizer_cache`.
    let oai_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-oai-bypass"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                json!({
                    "model": "gpt-4o",
                    "stream": false,
                    "messages": [{ "role": "user", "content": "hi" }]
                })
                .to_string(),
            ),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-hot"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_codex__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await;
    let oai_resp = match oai_out {
        Ok(UnifiedExecutionOutcome::Immediate(resp)) => resp,
        other => panic!("expected immediate OpenAI response, got {other:?}"),
    };
    assert_eq!(
        oai_resp.status.as_u16(),
        200,
        "unexpected OpenAI body: {}",
        String::from_utf8_lossy(&oai_resp.body)
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(
        runner.anthropic_sanitizer_cache().cached_len(),
        0,
        "OpenAI requests must not eagerly parse AnthropicSanitizerConfig"
    );

    let send_anthropic = |req_id: &str, inbound_sig: &str| {
        let runner = &runner;
        let req_id = CompactString::from(req_id);
        let inbound_sig = inbound_sig.to_owned();
        async move {
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: req_id,
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from(
                        json!({
                            "model": "claude-sonnet-4-6",
                            "max_tokens": 2048,
                            "thinking": { "type": "enabled", "budget_tokens": 1024 },
                            "messages": [
                                { "role": "user", "content": "turn 1" },
                                { "role": "assistant", "content": [
                                    { "type": "thinking", "thinking": "thought", "signature": inbound_sig },
                                    { "type": "text", "text": "reply" }
                                ]},
                                { "role": "user", "content": "turn 2" }
                            ]
                        })
                        .to_string(),
                    ),
                    api_key: ApiKeyAuthRecord {
                        id: CompactString::const_new("ak-hot"),
                        status: CompactString::const_new("active"),
                        tier_policy: Some(json!({ "category": "api" })),
                        allowed_pool_ids: vec![
                            CompactString::const_new("__virtual_claude__"),
                            CompactString::const_new("__virtual_codex__"),
                        ],
                        ..Default::default()
                    },
                    client_ip: None,
                    device_id: None,
                })
                .await;
            let Ok(UnifiedExecutionOutcome::Immediate(resp)) = out else {
                panic!("expected immediate Anthropic response");
            };
            resp.status.as_u16()
        }
    };

    // 2. Anthropic request populates cache once and replaces signature from V1 pool.
    assert_eq!(send_anthropic("req-ant-v1-a", "TAMPERED_1").await, 200);
    assert_eq!(runner.anthropic_sanitizer_cache().cached_len(), 1);
    assert_eq!(send_anthropic("req-ant-v1-b", "TAMPERED_2").await, 200);
    assert_eq!(runner.anthropic_sanitizer_cache().cached_len(), 1);
    {
        let bodies = seen.lock().unwrap();
        let sigs1 = extract_wire_thinking_signatures(&bodies[1].1);
        let sigs2 = extract_wire_thinking_signatures(&bodies[2].1);
        assert_eq!(sigs1.len(), 1);
        assert_eq!(sigs2.len(), 1);
        assert!(["EpMCCos_HOT_V1_A", "EvUCCos_HOT_V1_B"].contains(&sigs1[0].as_str()));
        assert!(["EpMCCos_HOT_V1_A", "EvUCCos_HOT_V1_B"].contains(&sigs2[0].as_str()));
    }

    // 3. Hot reload routing.json to V2 pool -> next request immediately uses V2.
    write_routing(true, &["EswECos_HOT_V2_ONLY"]);
    view.reload_routing_now();
    assert_eq!(send_anthropic("req-ant-v2", "TAMPERED_3").await, 200);
    assert_eq!(runner.anthropic_sanitizer_cache().cached_len(), 1);
    {
        let bodies = seen.lock().unwrap();
        assert_eq!(
            extract_wire_thinking_signatures(&bodies[3].1),
            vec!["EswECos_HOT_V2_ONLY"]
        );
    }

    // 4. Hot reload routing.json to disable pool -> next request preserves inbound signature as-is.
    write_routing(false, &["EswECos_HOT_V2_ONLY"]);
    view.reload_routing_now();
    assert_eq!(
        send_anthropic("req-ant-off", "CLIENT_ORIGINAL_KEEP").await,
        200
    );
    assert_eq!(runner.anthropic_sanitizer_cache().cached_len(), 1);
    {
        let bodies = seen.lock().unwrap();
        assert_eq!(
            extract_wire_thinking_signatures(&bodies[4].1),
            vec!["CLIENT_ORIGINAL_KEEP"]
        );
    }

    server.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

fn wire_has_enabled_thinking(body: &str) -> bool {
    let val: Value = serde_json::from_str(body).unwrap();
    val.get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| matches!(t, "enabled" | "adaptive"))
}

pub(super) fn build_single_anthropic_runner(
    base_url: &str,
    api_key: Option<&str>,
    routing: Value,
) -> FailoverRunner {
    let engine = Arc::new(scheduler_core::SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    let node: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
        "node_key": "api_endpoint:sig-test", "node_type": "api_endpoint", "node_id": "sig-test",
        "provider": "anthropic", "protocol": "anthropic", "enabled": true,
        "weight_tier": 5, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
    }))
    .unwrap();
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-sig-test"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![node],
            pools: vec![scheduler_proto::PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![scheduler_proto::PoolMemberConfig {
                    node_key: NodeKey::from("api_endpoint:sig-test"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("sig-test"),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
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
    let mut ep = make_qa_endpoint("sig-test", base_url, "anthropic", true);
    if let Some(key) = api_key {
        ep.api_key = key.to_owned();
    }
    let fleet = Arc::new(QaTestFleetStore {
        routing,
        endpoints: vec![ep],
    });
    FailoverRunner::new(
        engine,
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet,
            Arc::new(AllowLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(30),
        )),
    )
}

pub(super) async fn exec_anthropic_json_or_sse(
    runner: &FailoverRunner,
    req_id: &str,
    body: Value,
) -> (u16, String) {
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(body.to_string()),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-sig-test"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .expect("execute_unified ok");
    match outcome {
        UnifiedExecutionOutcome::Immediate(resp) => (
            resp.status.as_u16(),
            String::from_utf8_lossy(&resp.body).into_owned(),
        ),
        UnifiedExecutionOutcome::Stream(mut stream) => {
            let status = stream.status.as_u16();
            let mut buf = Vec::new();
            while let Some(chunk) = stream.body_rx.recv().await {
                buf.extend_from_slice(&chunk);
            }
            (status, String::from_utf8_lossy(&buf).into_owned())
        }
        UnifiedExecutionOutcome::FallbackToNode => panic!("unexpected FallbackToNode"),
    }
}

/// End-to-end continuous 5-turn conversation (text -> text -> 2-step interleaved tool loop -> SSE
/// streaming + mid-tool-loop failover switch) comparing preserve, strip, and pool-replace schemes.
#[tokio::test]
async fn continuous_multi_turn_and_tool_loop_sse_and_json_signature_schemes() {
    let pool = vec![
        "EpgCCosBCBAYAipA_CONT_COMPACT_1".to_owned(),
        "ErgECokBCA8YAipA_CONT_COMPACT_2".to_owned(),
        "CAISoAQKiAEIEBgC_CONT_V2_3".to_owned(),
        "EvUBGgyfeWS8IC1G_CONT_V0_4".to_owned(),
    ];
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_srv = Arc::clone(&seen);
    let seq = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seq_srv = Arc::clone(&seq);

    let (base_url, server) = spawn_qa_mock_server(move |req| {
        let seen = Arc::clone(&seen_srv);
        let seq = Arc::clone(&seq_srv);
        async move {
            let body_bytes = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            let body_str = String::from_utf8_lossy(&body_bytes).into_owned();
            let parsed: Value = serde_json::from_str(&body_str).unwrap();
            let is_stream = parsed.get("stream").and_then(Value::as_bool) == Some(true);
            seen.lock().unwrap().push(body_str);
            let turn_no = seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let model_sig = format!("EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_{turn_no}");

            if is_stream {
                let half = model_sig.len() / 2;
                let sse = format!(
                    "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_sse_{turn_no}\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{{\"input_tokens\":10,\"output_tokens\":1}}}}}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"stream thought\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"{}\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"{}\"}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_delta\",\"text\":\"sse-ok-{turn_no}\"}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":1}}\n\n\
event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":20}}}}\n\n\
event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                    &model_sig[..half],
                    &model_sig[half..]
                );
                http::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(http_body_util::Full::new(Bytes::from(sse)))
                    .unwrap()
            } else {
                let reply = json!({
                    "id": format!("msg_cont_{turn_no}"),
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [
                        { "type": "thinking", "thinking": format!("turn {turn_no} plan"), "signature": model_sig },
                        { "type": "text", "text": format!("reply {turn_no}") }
                    ],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 10, "output_tokens": 20 }
                })
                .to_string();
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(reply)))
                    .unwrap()
            }
        }
    })
    .await;

    let runner = build_single_anthropic_runner(
        &base_url,
        None,
        json!({
            "compatibility": { "preserve_thinking_signatures": false },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": {
                    "enabled": true,
                    "signatures": pool
                }
            }
        }),
    );

    let tools = json!([{
        "name": "lookup",
        "description": "Lookup key",
        "input_schema": { "type": "object", "properties": { "k": { "type": "string" } }, "required": ["k"] }
    }]);

    // Turn 1: fresh conversation (no inbound thinking) -> must NOT inject any signature, and must
    // return the model's newly produced signature untouched.
    let (s1, b1) = exec_anthropic_json_or_sse(
        &runner,
        "cont-t1",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 2048,
            "thinking": { "type": "enabled", "budget_tokens": 1024 },
            "messages": [{ "role": "user", "content": "turn 1" }]
        }),
    )
    .await;
    assert_eq!(s1, 200);
    assert!(b1.contains("EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_1"));
    assert!(extract_wire_thinking_signatures(&seen.lock().unwrap()[0]).is_empty());

    // Turn 2..4: continuous conversation escalating through text turn -> active tool loop ->
    // 2-step interleaved tool loop via SSE streaming (`stream: true`).
    let (s2, b2) = exec_anthropic_json_or_sse(
        &runner,
        "cont-t2",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 2048,
            "thinking": { "type": "enabled", "budget_tokens": 1024 },
            "messages": [
                { "role": "user", "content": "turn 1" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "turn 1 plan", "signature": "EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_1" },
                    { "type": "text", "text": "reply 1" }
                ]},
                { "role": "user", "content": "turn 2" }
            ]
        }),
    )
    .await;
    assert_eq!(s2, 200);
    assert!(b2.contains("EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_2"));
    {
        let wire = &seen.lock().unwrap()[1];
        let sigs = extract_wire_thinking_signatures(wire);
        assert_eq!(sigs.len(), 1);
        assert!(pool.contains(&sigs[0]));
        assert_ne!(sigs[0], "EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_1");
    }

    // Turn 3 (SSE streaming, 2-step active tool loop + 1 prior text turn = 3 historical signatures,
    // including an Opus 4.7/5 empty-text `thinking: ""` block!).
    let (s3, b3) = exec_anthropic_json_or_sse(
        &runner,
        "cont-t3-sse-tool-loop",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 2048,
            "stream": true,
            "tools": tools,
            "thinking": { "type": "enabled", "budget_tokens": 1024 },
            "messages": [
                { "role": "user", "content": "turn 1" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "turn 1 plan", "signature": "EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_1" },
                    { "type": "text", "text": "reply 1" }
                ]},
                { "role": "user", "content": "call alpha then beta" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "step 1 thought", "signature": "EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_2" },
                    { "type": "tool_use", "id": "toolu_01ContStep100000000001", "name": "lookup", "input": { "k": "alpha" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_01ContStep100000000001", "content": "120" }
                ]},
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "", "signature": "ErgECokBCA8YAipA_EMPTY_STEP_2" },
                    { "type": "tool_use", "id": "toolu_01ContStep200000000002", "name": "lookup", "input": { "k": "beta" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_01ContStep200000000002", "content": "340" }
                ]}
            ]
        }),
    )
    .await;
    assert_eq!(s3, 200);
    // Downstream SSE response preserves the upstream model's newly streamed signature intact.
    assert!(b3.contains("signature_delta"));
    let reassembled_sse_sig: String = b3
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|raw| serde_json::from_str::<Value>(raw.trim()).ok())
        .filter_map(|ev| {
            let delta = ev.get("delta")?;
            (delta.get("type").and_then(Value::as_str) == Some("signature_delta"))
                .then(|| delta.get("signature").and_then(Value::as_str))
                .flatten()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(reassembled_sse_sig, "EpgCCosBCBAYAipA_UPSTREAM_NEW_SIG_3");
    {
        let wire = &seen.lock().unwrap()[2];
        assert!(
            wire_has_enabled_thinking(wire),
            "pool-replaced 2-step open tool loop must keep thinking enabled: {wire}"
        );
        let sigs = extract_wire_thinking_signatures(wire);
        assert_eq!(sigs.len(), 3, "{wire}");
        assert_eq!(
            sigs.iter().collect::<std::collections::HashSet<_>>().len(),
            3,
            "all 3 historical signatures in continuous tool loop should draw distinct pool entries: {sigs:?}"
        );
        assert!(sigs.iter().all(|s| pool.contains(s)));
    }

    server.abort();

    // Mid-conversation slot-switch failover during an active open tool loop:
    // compare `on_switch=false, pool=off` (strips & downgrades thinking) vs
    // `on_switch=false, pool=on` (replaces from pool & keeps thinking enabled!).
    for use_pool in [false, true] {
        let seen_b: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let seen_b_srv = Arc::clone(&seen_b);
        let (url_a, srv_a) = spawn_qa_mock_server(|_req| async {
            http::Response::builder()
                .status(503)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#,
                )))
                .unwrap()
        })
        .await;
        let (url_b, srv_b) = spawn_qa_mock_server(move |req| {
            let seen_b = Arc::clone(&seen_b_srv);
            async move {
                let body = http_body_util::BodyExt::collect(req.into_body())
                    .await
                    .unwrap()
                    .to_bytes();
                seen_b
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).into_owned());
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(
                        json!({
                            "id": "msg_sw_tool", "type": "message", "role": "assistant",
                            "model": "claude-sonnet-4-6",
                            "content": [{ "type": "text", "text": "tool-done" }],
                            "stop_reason": "end_turn",
                            "usage": { "input_tokens": 1, "output_tokens": 1 }
                        })
                        .to_string(),
                    )))
                    .unwrap()
            }
        })
        .await;

        let engine = Arc::new(scheduler_core::SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
        let node_a: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
            "node_key": "api_endpoint:sw-a", "node_type": "api_endpoint", "node_id": "sw-a",
            "provider": "anthropic", "protocol": "anthropic", "enabled": true,
            "weight_tier": 10, "sub_weight": 100, "capacity": { "max_concurrency": 4 }
        }))
        .unwrap();
        let node_b: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
            "node_key": "api_endpoint:sw-b", "node_type": "api_endpoint", "node_id": "sw-b",
            "provider": "anthropic", "protocol": "anthropic", "enabled": true,
            "weight_tier": 1, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
        }))
        .unwrap();
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-sw-tool"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: scheduler_proto::ConfigSnapshot {
                config_version: 1,
                nodes: vec![node_a, node_b],
                pools: vec![scheduler_proto::PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![
                        scheduler_proto::PoolMemberConfig {
                            node_key: NodeKey::from("api_endpoint:sw-a"),
                            node_type: NodeType::ApiEndpoint,
                            node_id: CompactString::const_new("sw-a"),
                            enabled: true,
                            member_role: scheduler_proto::MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        scheduler_proto::PoolMemberConfig {
                            node_key: NodeKey::from("api_endpoint:sw-b"),
                            node_type: NodeType::ApiEndpoint,
                            node_id: CompactString::const_new("sw-b"),
                            enabled: true,
                            member_role: scheduler_proto::MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let fleet = Arc::new(QaTestFleetStore {
            routing: json!({
                "compatibility": {
                    "preserve_thinking_signatures": true,
                    "preserve_thinking_signatures_on_switch": false
                },
                "failover": {
                    "max_same_account_retries": 0,
                    "max_account_switches": 2,
                    "max_accounts_per_request": 2
                },
                "anthropic": {
                    "official_cc_passthrough_enabled": false,
                    "thinking_signature_pool": {
                        "enabled": use_pool,
                        "signatures": pool
                    }
                }
            }),
            endpoints: vec![
                make_qa_endpoint("sw-a", &url_a, "anthropic", true),
                make_qa_endpoint("sw-b", &url_b, "anthropic", true),
            ],
        });
        let sw_runner = FailoverRunner::new(
            engine,
            Arc::new(QaTestAuthStore),
            fleet.clone(),
            Arc::new(QaTestLogSink),
            Arc::new(QaAllowAllGate),
            Arc::new(crate::crag_uds::CragUdsClient::new(
                std::path::PathBuf::from("/virtual"),
                fleet,
                Arc::new(AllowLicense),
            )),
            Arc::new(crate::api_direct::ApiDirectClient::new(
                Duration::from_secs(5),
            )),
        );

        let (st, _) = exec_anthropic_json_or_sse(
            &sw_runner,
            &format!("req-sw-tool-{use_pool}"),
            json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 2048,
                "tools": tools,
                "thinking": { "type": "enabled", "budget_tokens": 1024 },
                "messages": [
                    { "role": "user", "content": "lookup alpha" },
                    { "role": "assistant", "content": [
                        { "type": "thinking", "thinking": "slot-a plan", "signature": "OLD_SLOT_A_SIG" },
                        { "type": "tool_use", "id": "toolu_01SwTool00000000000001", "name": "lookup", "input": { "k": "alpha" } }
                    ]},
                    { "role": "user", "content": [
                        { "type": "tool_result", "tool_use_id": "toolu_01SwTool00000000000001", "content": "120" }
                    ]}
                ]
            }),
        )
        .await;
        srv_a.abort();
        srv_b.abort();
        assert_eq!(st, 200);
        let wire_b = &seen_b.lock().unwrap()[0];
        if use_pool {
            assert!(
                wire_has_enabled_thinking(wire_b),
                "pool-active failover mid-tool-loop must keep thinking enabled: {wire_b}"
            );
            let sigs = extract_wire_thinking_signatures(wire_b);
            assert_eq!(sigs.len(), 1);
            assert!(pool.contains(&sigs[0]));
        } else {
            assert!(
                !wire_has_enabled_thinking(wire_b),
                "strip-on-switch failover mid-tool-loop without pool must downgrade thinking: {wire_b}"
            );
            assert!(extract_wire_thinking_signatures(wire_b).is_empty());
        }
    }
}

/// Resumed 4-turn conversation (foreign/corrupted signatures across V0/V1/V2 + empty thinking +
/// `redacted_thinking` + active tool loop) tested against BOTH:
/// 1. A silent-downgrade upstream (returning HTTP 200 without thinking whenever
///    any inbound signature is unrecognized, so reactive 400 `signature_repair` never triggers);
/// 2. A strict HTTP 400 upstream (returning official `Invalid signature in thinking`).
#[tokio::test]
async fn resumed_conversation_against_silent_downgrade_and_strict_400_upstreams() {
    let valid_pool = vec![
        "EpgCCosBCBAYAipA_VALID_UPSTREAM_1".to_owned(),
        "ErgECokBCA8YAipA_VALID_UPSTREAM_2".to_owned(),
        "CAISoAQKiAEIEBgC_VALID_UPSTREAM_3".to_owned(),
    ];
    let valid_set: std::collections::HashSet<String> = valid_pool.iter().cloned().collect();

    let spawn_mode_server = |silent_downgrade: bool| {
        let valid_set = valid_set.clone();
        async move {
            let seen: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
            let seen_srv = Arc::clone(&seen);
            let (url, srv) = spawn_qa_mock_server(move |req| {
                let seen = Arc::clone(&seen_srv);
                let valid_set = valid_set.clone();
                async move {
                    let body = http_body_util::BodyExt::collect(req.into_body())
                        .await
                        .unwrap()
                        .to_bytes();
                    let body_str = String::from_utf8_lossy(&body).into_owned();
                    let wire_sigs = extract_wire_thinking_signatures(&body_str);
                    let thinking_on = wire_has_enabled_thinking(&body_str);
                    let any_invalid = wire_sigs.iter().any(|s| !valid_set.contains(s));
                    seen.lock().unwrap().push(body_str);

                    if any_invalid && !silent_downgrade {
                        return http::Response::builder()
                            .status(400)
                            .header("content-type", "application/json")
                            .body(http_body_util::Full::new(Bytes::from(error_body(OFFICIAL))))
                            .unwrap();
                    }
                    let emit_thinking = thinking_on && !any_invalid;
                    let content = if emit_thinking {
                        json!([
                            { "type": "thinking", "thinking": "fresh resumed reasoning", "signature": "EpgCCosBCBAYAipA_FRESH_RESUME_OUT" },
                            { "type": "text", "text": "resumed-ok" }
                        ])
                    } else {
                        json!([{ "type": "text", "text": "resumed-no-thinking" }])
                    };
                    http::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(http_body_util::Full::new(Bytes::from(
                            json!({
                                "id": "msg_resume", "type": "message", "role": "assistant",
                                "model": "claude-sonnet-4-6",
                                "content": content,
                                "stop_reason": "end_turn",
                                "usage": { "input_tokens": 10, "output_tokens": 10 }
                            })
                            .to_string(),
                        )))
                        .unwrap()
                }
            })
            .await;
            (url, srv, seen)
        }
    };

    let resumed_text_body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 2048,
        "thinking": { "type": "enabled", "budget_tokens": 1024 },
        "messages": [
            { "role": "user", "content": "turn 1" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "old v0 thought", "signature": "EvUBGgyfeWS8IC1G_FOREIGN_BROKEN_1" },
                { "type": "text", "text": "ans 1" }
            ]},
            { "role": "user", "content": "turn 2" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "", "signature": "CAISrQQKhwEIEBgC_FOREIGN_BROKEN_2" },
                { "type": "text", "text": "ans 2" }
            ]},
            { "role": "user", "content": "resume turn 3" }
        ]
    });

    let resumed_tool_body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 2048,
        "tools": [{
            "name": "ping_db",
            "description": "Ping db",
            "input_schema": { "type": "object", "properties": { "k": { "type": "string" } }, "required": ["k"] }
        }],
        "thinking": { "type": "enabled", "budget_tokens": 1024 },
        "messages": [
            { "role": "user", "content": "check db" },
            { "role": "assistant", "content": [
                { "type": "redacted_thinking", "data": "FOREIGN_REDACTED_BLOB" },
                { "type": "thinking", "thinking": "old tool thought", "signature": "FOREIGN_BROKEN_TOOL_SIG" },
                { "type": "tool_use", "id": "toolu_01ResumeTool0000000001", "name": "ping_db", "input": { "k": "health" } }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "toolu_01ResumeTool0000000001", "content": "ok" }
            ]}
        ]
    });

    let resp_has_thinking = |body: &str| -> bool {
        let v: Value = serde_json::from_str(body).unwrap();
        v.get("content")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("thinking"))
            })
    };

    // 1. Silent-downgrade upstream (models relays that silently drop thinking instead of 400):
    let (silent_url, silent_srv, silent_seen) = spawn_mode_server(true).await;

    // Scheme A: `preserve=true, pool=off, repair=true` -> reactive repair NEVER fires because
    // upstream returns HTTP 200 without thinking!
    let r_preserve = build_single_anthropic_runner(
        &silent_url,
        None,
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": { "official_cc_passthrough_enabled": false }
        }),
    );
    let (st_a, body_a) = exec_anthropic_json_or_sse(
        &r_preserve,
        "resume-silent-preserve",
        resumed_text_body.clone(),
    )
    .await;
    assert_eq!(st_a, 200);
    assert!(
        !resp_has_thinking(&body_a),
        "silent-downgrade upstream kills thinking when foreign signatures are passed through"
    );
    assert_eq!(silent_seen.lock().unwrap().len(), 1);

    // Scheme B: `preserve=false, pool=off` -> text resume strips broken history and KEEPS thinking,
    // while tool-loop resume strips history and safely downgrades thinking.
    let r_strip = build_single_anthropic_runner(
        &silent_url,
        None,
        json!({
            "compatibility": { "preserve_thinking_signatures": false },
            "anthropic": { "official_cc_passthrough_enabled": false }
        }),
    );
    let (st_b_txt, body_b_txt) = exec_anthropic_json_or_sse(
        &r_strip,
        "resume-silent-strip-text",
        resumed_text_body.clone(),
    )
    .await;
    assert_eq!(st_b_txt, 200);
    assert!(resp_has_thinking(&body_b_txt));
    let (st_b_tool, body_b_tool) = exec_anthropic_json_or_sse(
        &r_strip,
        "resume-silent-strip-tool",
        resumed_tool_body.clone(),
    )
    .await;
    assert_eq!(st_b_tool, 200);
    assert!(!resp_has_thinking(&body_b_tool));

    // Scheme C: `pool=on` (proactive replacement with valid compact pool + `preserve=false`) ->
    // recovers full thinking on BOTH text resume AND mixed `redacted_thinking`+`thinking` tool-loop resume!
    let r_pool = build_single_anthropic_runner(
        &silent_url,
        None,
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": false },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": { "enabled": true, "signatures": valid_pool }
            }
        }),
    );
    let (st_c_txt, body_c_txt) = exec_anthropic_json_or_sse(
        &r_pool,
        "resume-silent-pool-text",
        resumed_text_body.clone(),
    )
    .await;
    assert_eq!(st_c_txt, 200);
    assert!(resp_has_thinking(&body_c_txt));
    let (st_c_tool, body_c_tool) = exec_anthropic_json_or_sse(
        &r_pool,
        "resume-silent-pool-tool",
        resumed_tool_body.clone(),
    )
    .await;
    assert_eq!(st_c_tool, 200);
    assert!(
        resp_has_thinking(&body_c_tool),
        "pool-active resume mid-tool-loop with co-located foreign redacted_thinking must preserve thinking"
    );
    let last_tool_wire = silent_seen.lock().unwrap().last().unwrap().clone();
    assert!(!last_tool_wire.contains("FOREIGN_REDACTED_BLOB"));
    assert!(wire_has_enabled_thinking(&last_tool_wire));
    silent_srv.abort();

    // 2. Strict HTTP 400 upstream (models official Anthropic):
    let (strict_url, strict_srv, strict_seen) = spawn_mode_server(false).await;
    let r_strict_pool = build_single_anthropic_runner(
        &strict_url,
        None,
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": false },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": { "enabled": true, "signatures": valid_pool }
            }
        }),
    );
    let (st_ok, body_ok) = exec_anthropic_json_or_sse(
        &r_strict_pool,
        "resume-strict-valid-pool",
        resumed_tool_body.clone(),
    )
    .await;
    assert_eq!(st_ok, 200);
    assert!(resp_has_thinking(&body_ok));
    assert_eq!(
        strict_seen.lock().unwrap().len(),
        1,
        "valid pool succeeds on first attempt without needing 400 retry"
    );

    // If pool entries are themselves rejected by strict upstream, `signature_repair=true` retries
    // once with replacement suppressed and signatures stripped.
    let r_strict_bad_pool = build_single_anthropic_runner(
        &strict_url,
        None,
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": { "enabled": true, "signatures": ["STALE_POOL_SIG_REJECTED"] }
            }
        }),
    );
    let before = strict_seen.lock().unwrap().len();
    let (st_repaired, body_repaired) = exec_anthropic_json_or_sse(
        &r_strict_bad_pool,
        "resume-strict-bad-pool-repair",
        resumed_text_body,
    )
    .await;
    assert_eq!(st_repaired, 200);
    assert!(resp_has_thinking(&body_repaired));
    assert_eq!(strict_seen.lock().unwrap().len(), before + 2);
    assert_eq!(
        extract_wire_thinking_signatures(&strict_seen.lock().unwrap()[before]),
        vec!["STALE_POOL_SIG_REJECTED", "STALE_POOL_SIG_REJECTED"]
    );
    assert!(extract_wire_thinking_signatures(&strict_seen.lock().unwrap()[before + 1]).is_empty());

    // 3. Default `preserve_thinking_signatures = true` + `pool = on` on an adaptive-only model
    //    (`claude-opus-4-7`, `thinking: { "type": "adaptive" }`) with omitted `thinking: ""`
    //    and a co-located `redacted_thinking` block inside an active tool loop.
    let r_default_adaptive = build_single_anthropic_runner(
        &strict_url,
        None,
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": { "enabled": true, "signatures": valid_pool }
            }
        }),
    );
    let adaptive_before = strict_seen.lock().unwrap().len();
    let (st_adapt, body_adapt) = exec_anthropic_json_or_sse(
        &r_default_adaptive,
        "resume-strict-adaptive-default-preserve-pool",
        json!({
            "model": "claude-opus-4-7",
            "max_tokens": 2048,
            "tools": [{
                "name": "ping_db",
                "description": "Ping db",
                "input_schema": { "type": "object", "properties": { "k": { "type": "string" } }, "required": ["k"] }
            }],
            "thinking": { "type": "adaptive" },
            "messages": [
                { "role": "user", "content": "check db on opus 4.7" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "", "signature": "FOREIGN_OPUS47_ADAPTIVE_SIG" },
                    { "type": "tool_use", "id": "toolu_01AdaptTool00000000001", "name": "ping_db", "input": { "k": "health" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_01AdaptTool00000000001", "content": "ok" }
                ]}
            ]
        }),
    )
    .await;
    assert_eq!(st_adapt, 200);
    assert!(resp_has_thinking(&body_adapt));
    let adapt_wire = strict_seen.lock().unwrap()[adaptive_before].clone();
    assert!(
        wire_has_enabled_thinking(&adapt_wire),
        "adaptive thinking must stay enabled on default preserve+pool: {adapt_wire}"
    );
    let adapt_parsed: Value = serde_json::from_str(&adapt_wire).unwrap();
    assert_eq!(
        adapt_parsed
            .get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str),
        Some("adaptive")
    );
    let adapt_sigs = extract_wire_thinking_signatures(&adapt_wire);
    assert_eq!(adapt_sigs.len(), 1);
    assert!(valid_pool.contains(&adapt_sigs[0]));
    strict_srv.abort();
}

fn live_thinking_param_for_model(model: &str) -> (Value, bool) {
    let lower = model.to_ascii_lowercase();
    if lower.contains("opus-4-7")
        || lower.contains("opus-4-8")
        || lower.contains("-5")
        || lower.contains("fable")
        || lower.contains("mythos")
    {
        (json!({ "type": "adaptive" }), true)
    } else {
        (json!({ "type": "enabled", "budget_tokens": 1024 }), false)
    }
}

/// Opt-in live end-to-end verification driving the real `FailoverRunner` + `ApiDirectClient` +
/// `AnthropicPreSanitizer` against a live Anthropic-compatible upstream configured via env vars:
/// `VM2_LIVE_ANTHROPIC_BASE_URL` and `VM2_LIVE_ANTHROPIC_API_KEY`.
#[tokio::test]
#[ignore = "requires live upstream env vars VM2_LIVE_ANTHROPIC_BASE_URL and VM2_LIVE_ANTHROPIC_API_KEY"]
async fn live_anthropic_thinking_signature_schemes_against_configured_site() {
    let base_url = std::env::var("VM2_LIVE_ANTHROPIC_BASE_URL")
        .expect("set VM2_LIVE_ANTHROPIC_BASE_URL to run live signature verification");
    let api_key = std::env::var("VM2_LIVE_ANTHROPIC_API_KEY")
        .expect("set VM2_LIVE_ANTHROPIC_API_KEY to run live signature verification");
    let model = std::env::var("VM2_LIVE_ANTHROPIC_MODEL")
        .unwrap_or_else(|_| "claude-sonnet-4-6".to_owned());
    let (thinking_param, is_adaptive) = live_thinking_param_for_model(&model);
    let attach_effort = |mut body: Value| -> Value {
        if is_adaptive && let Some(obj) = body.as_object_mut() {
            obj.insert("output_config".to_owned(), json!({ "effort": "high" }));
        }
        body
    };

    let extract_resp_thinking = |raw: &str| -> Option<(String, String)> {
        let v: Value = serde_json::from_str(raw).ok()?;
        let arr = v.get("content")?.as_array()?;
        for b in arr {
            if b.get("type").and_then(Value::as_str) == Some("thinking")
                && let Some(sig) = b
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                let text = b
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                return Some((text, sig.to_owned()));
            }
        }
        None
    };

    // 1. Harvest 2 compact verified signatures directly through `FailoverRunner`.
    let harvest_runner = build_single_anthropic_runner(
        &base_url,
        Some(&api_key),
        json!({
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": { "official_cc_passthrough_enabled": false }
        }),
    );
    let mut pool = Vec::new();
    let harvest_prompts = if is_adaptive {
        [
            "Solve step by step: find the smallest positive integer x with x % 7 = 3 and x % 11 = 5.",
            "Solve step by step: find the smallest positive integer x with x % 7 = 4 and x % 13 = 5.",
        ]
    } else {
        ["Reply only: A", "Reply only: B"]
    };
    for (idx, prompt) in harvest_prompts.iter().enumerate() {
        let (st, raw) = exec_anthropic_json_or_sse(
            &harvest_runner,
            &format!("live-harvest-{idx}"),
            attach_effort(json!({
                "model": model,
                "max_tokens": 2048,
                "thinking": thinking_param,
                "messages": [{ "role": "user", "content": prompt }]
            })),
        )
        .await;
        assert_eq!(st, 200, "live harvest failed: {raw}");
        let (_, sig) = extract_resp_thinking(&raw)
            .unwrap_or_else(|| panic!("expected thinking signature from live harvest: {raw}"));
        pool.push(sig);
    }

    // 2. Resumed conversation with 2 broken foreign signatures through `thinking_signature_pool`
    //    under default `preserve_thinking_signatures = true` (most common deployment config).
    let default_pool_runner = build_single_anthropic_runner(
        &base_url,
        Some(&api_key),
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": { "enabled": true, "signatures": pool }
            }
        }),
    );
    let (st_resume, raw_resume) = exec_anthropic_json_or_sse(
        &default_pool_runner,
        "live-resume-default-pool",
        attach_effort(json!({
            "model": model,
            "max_tokens": 2048,
            "thinking": thinking_param,
            "messages": [
                { "role": "user", "content": "Remember code=42." },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "old thought 1", "signature": "foreign_broken_sig_turn_1" },
                    { "type": "text", "text": "Remembered 42." }
                ]},
                { "role": "user", "content": "Also offset=8." },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "", "signature": "foreign_broken_sig_turn_2" },
                    { "type": "text", "text": "Remembered offset 8." }
                ]},
                { "role": "user", "content": "Find the smallest prime > 100 congruent to (code + offset) mod 13, step by step." }
            ]
        })),
    )
    .await;
    assert_eq!(st_resume, 200, "live resume failed: {raw_resume}");
    let (t3_text, t3_sig) = extract_resp_thinking(&raw_resume).unwrap_or_else(|| {
        panic!("pool-replaced resumed conversation must keep thinking: {raw_resume}")
    });

    // 3. Continuous SSE streaming follow-up turn through `FailoverRunner`.
    let (st_sse, raw_sse) = exec_anthropic_json_or_sse(
        &default_pool_runner,
        "live-continuous-sse",
        attach_effort(json!({
            "model": model,
            "max_tokens": 2048,
            "stream": true,
            "thinking": thinking_param,
            "messages": [
                { "role": "user", "content": "Remember code=42 and offset=8." },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": t3_text, "signature": t3_sig },
                    { "type": "text", "text": "50" }
                ]},
                { "role": "user", "content": "Solve step by step: smallest integer y > 0 with y % 7 = 3 and y % 11 = 5." }
            ]
        })),
    )
    .await;
    assert_eq!(st_sse, 200, "live continuous SSE failed: {raw_sse}");
    let sse_sig: String = raw_sse
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|raw| serde_json::from_str::<Value>(raw.trim()).ok())
        .filter_map(|ev| {
            let delta = ev.get("delta")?;
            (delta.get("type").and_then(Value::as_str) == Some("signature_delta"))
                .then(|| delta.get("signature").and_then(Value::as_str))
                .flatten()
                .map(str::to_owned)
        })
        .collect();
    assert!(
        !sse_sig.is_empty(),
        "pool-replaced continuous SSE turn must stream a thinking signature_delta: {raw_sse}"
    );

    // 4. Continuous follow-up turn inside an active tool loop with mixed foreign `redacted_thinking`
    //    under strict `preserve_thinking_signatures = false` + `pool = on`.
    let strict_pool_runner = build_single_anthropic_runner(
        &base_url,
        Some(&api_key),
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": false },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": { "enabled": true, "signatures": pool }
            }
        }),
    );
    let (st_cont_tool, raw_cont_tool) = exec_anthropic_json_or_sse(
        &strict_pool_runner,
        "live-continuous-tool",
        attach_effort(json!({
            "model": model,
            "max_tokens": 2048,
            "tools": [{
                "name": "calc",
                "description": "Evaluate expression",
                "input_schema": { "type": "object", "properties": { "expr": { "type": "string" } }, "required": ["expr"] }
            }],
            "thinking": thinking_param,
            "messages": [
                { "role": "user", "content": "Use calc for 7*9, then find the smallest prime p > 200 with p % 13 == (result % 11). Show reasoning." },
                { "role": "assistant", "content": [
                    { "type": "redacted_thinking", "data": "Zm9yZWlnbl9yZWRhY3RlZF9ibG9i" },
                    { "type": "thinking", "thinking": t3_text, "signature": sse_sig },
                    { "type": "tool_use", "id": "toolu_01LiveToolLoop00000001", "name": "calc", "input": { "expr": "7*9" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_01LiveToolLoop00000001", "content": "63" }
                ]}
            ]
        })),
    )
    .await;
    assert_eq!(
        st_cont_tool, 200,
        "live continuous tool loop failed: {raw_cont_tool}"
    );
    assert!(
        extract_resp_thinking(&raw_cont_tool).is_some(),
        "pool-replaced continuous tool loop must preserve thinking: {raw_cont_tool}"
    );
}

#[tokio::test]
async fn zero_inject_pool_thinking_signature_replace_mode_overrides_global_toggle_end_to_end() {
    let pool_sigs = vec![
        "EpMCCosBCBAYAipA_ZERO_POOL_1".to_owned(),
        "EvUCCosBCBAYAipA_ZERO_POOL_2".to_owned(),
    ];
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let fail_next_with_400 = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_srv = Arc::clone(&seen);
    let fail_srv = Arc::clone(&fail_next_with_400);
    let (base_url, server) = spawn_qa_mock_server(move |req| {
        let seen = Arc::clone(&seen_srv);
        let fail_srv = Arc::clone(&fail_srv);
        async move {
            let body = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            let text = String::from_utf8_lossy(&body).into_owned();
            seen.lock().unwrap().push(text);
            if fail_srv.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let err = json!({
                    "type": "error",
                    "error": {
                        "type": "invalid_request_error",
                        "message": "messages.1.content.0: Invalid 'signature' in 'thinking' block"
                    }
                })
                .to_string();
                return http::Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(err)))
                    .unwrap();
            }
            let reply = json!({
                "id": "msg_zero_sig",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "content": [{ "type": "text", "text": "ok" }],
                "stop_reason": "end_turn",
                "usage": { "input_tokens": 1, "output_tokens": 1 }
            })
            .to_string();
            http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(reply)))
                .unwrap()
        }
    })
    .await;

    let run_case = |pool_prompt_mode: scheduler_proto::SystemPromptMode,
                    pool_sig_mode: scheduler_proto::ThinkingSignatureReplaceMode,
                    global_enabled: bool,
                    preserve_inbound: Option<bool>,
                    req_id: &'static str| {
        let base_url = base_url.clone();
        let pool_sigs = pool_sigs.clone();
        async move {
            let engine = Arc::new(scheduler_core::SchedulerEngine::new(
                scheduler_core::EngineOptions::default(),
            ));
            engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
            let node: scheduler_proto::BackendNodeConfig = serde_json::from_value(json!({
                "node_key": "api_endpoint:pool", "node_type": "api_endpoint", "node_id": "pool",
                "provider": "anthropic", "protocol": "anthropic", "enabled": true,
                "weight_tier": 5, "sub_weight": 10, "capacity": { "max_concurrency": 4 }
            }))
            .unwrap();
            engine.bootstrap(scheduler_proto::BootstrapRequest {
                controller_epoch: CompactString::const_new("ep-zero-sig"),
                role: scheduler_proto::Role::Leader,
                config_version: Some(1),
                config_snapshot: scheduler_proto::ConfigSnapshot {
                    config_version: 1,
                    nodes: vec![node],
                    pools: vec![scheduler_proto::PoolConfig {
                        id: CompactString::const_new("__virtual_claude__"),
                        provider_scope: scheduler_proto::ProviderScope::Anthropic,
                        system_prompt_mode: pool_prompt_mode,
                        thinking_signature_replace_mode: pool_sig_mode,
                        members: vec![scheduler_proto::PoolMemberConfig {
                            node_key: NodeKey::from("api_endpoint:pool"),
                            node_type: NodeType::ApiEndpoint,
                            node_id: CompactString::const_new("pool"),
                            enabled: true,
                            member_role: scheduler_proto::MemberRole::Active,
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
            let mut compat = serde_json::Map::new();
            if let Some(preserve) = preserve_inbound {
                compat.insert("preserve_thinking_signatures".to_owned(), json!(preserve));
            }
            let routing = json!({
                "compatibility": Value::Object(compat),
                "anthropic": {
                    "official_cc_passthrough_enabled": false,
                    "thinking_signature_pool": {
                        "enabled": global_enabled,
                        "signatures": pool_sigs,
                        "account_ids": []
                    }
                }
            });
            let fleet = Arc::new(QaTestFleetStore {
                routing,
                endpoints: vec![make_qa_endpoint("pool", &base_url, "anthropic", true)],
            });
            let runner = FailoverRunner::new(
                engine,
                Arc::new(QaTestAuthStore),
                fleet.clone(),
                Arc::new(QaTestLogSink),
                Arc::new(QaAllowAllGate),
                Arc::new(crate::crag_uds::CragUdsClient::new(
                    std::path::PathBuf::from("/virtual"),
                    fleet.clone(),
                    Arc::new(AllowLicense),
                )),
                Arc::new(crate::api_direct::ApiDirectClient::new(
                    Duration::from_secs(5),
                )),
            );
            let key = ApiKeyAuthRecord {
                id: CompactString::const_new("ak_zero_sig"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            };
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5-5",
                    "max_tokens": 256,
                    "thinking": { "type": "enabled", "budget_tokens": 1024 },
                    "messages": [
                        { "role": "user", "content": "turn 1" },
                        { "role": "assistant", "content": [
                            { "type": "thinking", "thinking": "step 1", "signature": "INBOUND_ORIG_SIG_1" },
                            { "type": "text", "text": "ans 1" }
                        ]},
                        { "role": "user", "content": "turn 2" }
                    ]
                }))
                .unwrap(),
            );
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::const_new(req_id),
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: body,
                    api_key: key,
                    client_ip: Some(CompactString::const_new("127.0.0.1")),
                    device_id: None,
                })
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!("expected Immediate 200 response for {req_id}");
            };
            assert_eq!(resp.status, StatusCode::OK, "case {req_id} failed");
        }
    };

    // Case 1: zero_inject pool with mode=On, global enabled=false, explicit preserve=true -> MUST replace!
    run_case(
        scheduler_proto::SystemPromptMode::ZeroInject,
        scheduler_proto::ThinkingSignatureReplaceMode::On,
        false,
        Some(true),
        "req_zero_on",
    )
    .await;
    // Case 2: zero_inject pool with mode=Off, global enabled=true, explicit preserve=true -> keeps original!
    run_case(
        scheduler_proto::SystemPromptMode::ZeroInject,
        scheduler_proto::ThinkingSignatureReplaceMode::Off,
        true,
        Some(true),
        "req_zero_off",
    )
    .await;
    // Case 3: non-zero_inject (Official) pool with mode=On, global enabled=false, preserve=true -> ignored!
    run_case(
        scheduler_proto::SystemPromptMode::Official,
        scheduler_proto::ThinkingSignatureReplaceMode::On,
        false,
        Some(true),
        "req_official_ignored",
    )
    .await;
    // Case 4: default routing (preserve_thinking_signatures omitted -> false) + zero_inject mode=On
    //         + global enabled=false -> MUST replace from pool despite default StripAll!
    run_case(
        scheduler_proto::SystemPromptMode::ZeroInject,
        scheduler_proto::ThinkingSignatureReplaceMode::On,
        false,
        None,
        "req_zero_on_default_strip",
    )
    .await;
    // Case 5: default routing (preserve_thinking_signatures omitted -> false) + zero_inject mode=Off
    //         + global enabled=true -> suppresses pool AND strips inbound thinking block!
    run_case(
        scheduler_proto::SystemPromptMode::ZeroInject,
        scheduler_proto::ThinkingSignatureReplaceMode::Off,
        true,
        None,
        "req_zero_off_default_strip",
    )
    .await;
    // Case 6: default routing (preserve omitted -> false, signature_repair omitted -> true)
    //         + zero_inject mode=On + upstream single-quoted 400 -> auto-repairs on retry with stripped thinking!
    fail_next_with_400.store(true, std::sync::atomic::Ordering::SeqCst);
    run_case(
        scheduler_proto::SystemPromptMode::ZeroInject,
        scheduler_proto::ThinkingSignatureReplaceMode::On,
        false,
        None,
        "req_zero_on_400_repair",
    )
    .await;

    server.abort();
    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 7);

    // Case 1 replaced with pool signature.
    assert!(
        !captured[0].contains("INBOUND_ORIG_SIG_1")
            && pool_sigs.iter().any(|s| captured[0].contains(s)),
        "zero_inject + On must replace even when global enabled=false: {}",
        captured[0]
    );
    // Case 2 kept original signature despite global enabled=true.
    assert!(
        captured[1].contains("INBOUND_ORIG_SIG_1"),
        "zero_inject + Off must suppress replacement even when global enabled=true: {}",
        captured[1]
    );
    // Case 3 kept original signature because pool is Official (not zero_inject).
    assert!(
        captured[2].contains("INBOUND_ORIG_SIG_1"),
        "non-zero_inject pool must ignore pool thinking_signature_replace_mode: {}",
        captured[2]
    );
    // Case 4 replaced despite omitted preserve_thinking_signatures (default false).
    assert!(
        !captured[3].contains("INBOUND_ORIG_SIG_1")
            && pool_sigs.iter().any(|s| captured[3].contains(s)),
        "zero_inject + On must replace even under default preserve_thinking_signatures=false: {}",
        captured[3]
    );
    // Case 5 suppressed replacement and stripped inbound thinking under default preserve=false.
    assert!(
        !captured[4].contains("INBOUND_ORIG_SIG_1")
            && !pool_sigs.iter().any(|s| captured[4].contains(s))
            && !captured[4].contains("\"signature\""),
        "zero_inject + Off under default preserve=false must strip inbound thinking: {}",
        captured[4]
    );
    // Case 6 attempt 1 replaced from pool, triggered single-quoted 400, attempt 2 stripped and succeeded!
    assert!(
        !captured[5].contains("INBOUND_ORIG_SIG_1")
            && pool_sigs.iter().any(|s| captured[5].contains(s)),
        "case 6 attempt 1 must send pool-replaced signature: {}",
        captured[5]
    );
    assert!(
        !captured[6].contains("INBOUND_ORIG_SIG_1")
            && !pool_sigs.iter().any(|s| captured[6].contains(s))
            && !captured[6].contains("\"signature\""),
        "case 6 retry under default signature_repair=true must strip thinking signatures: {}",
        captured[6]
    );
}

#[tokio::test]
async fn compat_mode_preserves_genuine_retries_unknown_via_pool_and_falls_back_to_strip() {
    let pool_sig = "EpgCCosBCBAYAipA_COMPAT_POOL_VALID_1".to_owned();
    let genuine_sig = "ErgECokBCA8YAipA_COMPAT_GENUINE_ISSUED".to_owned();
    let foreign_unknown_sig = "EvUBGgyfeWS8IC1G_COMPAT_EXTERNAL_UNKNOWN_400".to_owned();

    let seen: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_srv = Arc::clone(&seen);
    let pool_accept = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let pool_accept_srv = Arc::clone(&pool_accept);
    let genuine_srv = genuine_sig.clone();
    let pool_srv = pool_sig.clone();

    let (base_url, server) = spawn_qa_mock_server(move |req| {
        let seen = Arc::clone(&seen_srv);
        let pool_accept = Arc::clone(&pool_accept_srv);
        let genuine_srv = genuine_srv.clone();
        let pool_srv = pool_srv.clone();
        async move {
            let body = http_body_util::BodyExt::collect(req.into_body())
                .await
                .unwrap()
                .to_bytes();
            let body_str = String::from_utf8_lossy(&body).into_owned();
            let wire_sigs = extract_wire_thinking_signatures(&body_str);
            seen.lock().unwrap().push(body_str);

            let accept_pool = pool_accept.load(std::sync::atomic::Ordering::SeqCst);
            let bad = wire_sigs.iter().any(|s| {
                if s == &genuine_srv {
                    false
                } else if s == &pool_srv {
                    !accept_pool
                } else {
                    true
                }
            });
            if bad {
                return http::Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(http_body_util::Full::new(Bytes::from(error_body(OFFICIAL))))
                    .unwrap();
            }
            let reply = json!({
                "id": "msg_compat_ok",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [
                    { "type": "thinking", "thinking": "issued thought", "signature": genuine_srv },
                    { "type": "text", "text": "ok" }
                ],
                "stop_reason": "end_turn",
                "usage": { "input_tokens": 12, "output_tokens": 8 }
            });
            http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(http_body_util::Full::new(Bytes::from(reply.to_string())))
                .unwrap()
        }
    })
    .await;

    let runner = build_single_anthropic_runner(
        &base_url,
        None,
        json!({
            "failover": { "signature_repair": true },
            "compatibility": { "preserve_thinking_signatures": true },
            "anthropic": {
                "official_cc_passthrough_enabled": false,
                "thinking_signature_pool": {
                    "enabled": true,
                    "mode": "compat",
                    "signatures": [pool_sig]
                }
            }
        }),
    );

    // 1. Prime Turn 1 so the runner's target account records `genuine_sig` as its own signature.
    let (st1, _) = exec_anthropic_json_or_sse(
        &runner,
        "compat-prime",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "thinking": { "type": "enabled", "budget_tokens": 512 },
            "messages": [{ "role": "user", "content": "hi" }]
        }),
    )
    .await;
    assert_eq!(st1, 200);
    seen.lock().unwrap().clear();

    // 2. Same-account Turn 2 carrying `genuine_sig`: must pass through 100% untouched in 1 hop!
    let (st2, _) = exec_anthropic_json_or_sse(
        &runner,
        "compat-same-acct",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "thinking": { "type": "enabled", "budget_tokens": 512 },
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "issued thought", "signature": genuine_sig },
                    { "type": "text", "text": "ok" }
                ]},
                { "role": "user", "content": "follow up" }
            ]
        }),
    )
    .await;
    assert_eq!(st2, 200);
    {
        let hops = seen.lock().unwrap();
        assert_eq!(hops.len(), 1, "genuine same-account turn must take 1 hop");
        assert_eq!(
            extract_wire_thinking_signatures(&hops[0]),
            vec![genuine_sig.clone()],
            "genuine same-account signature must not be replaced"
        );
    }
    seen.lock().unwrap().clear();

    // 3. Unknown external signature (`foreign_unknown_sig`):
    //    - Hop 1 sends it untouched -> upstream returns 400 Invalid signature;
    //    - Hop 2 re-signs from pool (preserving `thinking` block!) -> upstream returns 200;
    //    - Turn 3 carrying both `foreign_unknown_sig` and `genuine_sig` proactively replaces ONLY
    //      `foreign_unknown_sig` in 1 hop while keeping `genuine_sig` untouched!
    let (st3, _) = exec_anthropic_json_or_sse(
        &runner,
        "compat-external-first",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "thinking": { "type": "enabled", "budget_tokens": 512 },
            "messages": [
                { "role": "user", "content": "ext 1" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "ext thought", "signature": foreign_unknown_sig },
                    { "type": "text", "text": "ext ans" }
                ]},
                { "role": "user", "content": "ext 2" }
            ]
        }),
    )
    .await;
    assert_eq!(st3, 200);
    {
        let hops = seen.lock().unwrap();
        assert_eq!(
            hops.len(),
            2,
            "first unknown foreign sig must retry once via pool"
        );
        assert_eq!(
            extract_wire_thinking_signatures(&hops[0]),
            vec![foreign_unknown_sig.clone()]
        );
        assert_eq!(
            extract_wire_thinking_signatures(&hops[1]),
            vec![pool_sig.clone()],
            "retry pass 1 must preserve thinking via pool signature instead of stripping"
        );
    }
    seen.lock().unwrap().clear();

    let (st4, _) = exec_anthropic_json_or_sse(
        &runner,
        "compat-external-followup",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "thinking": { "type": "enabled", "budget_tokens": 512 },
            "messages": [
                { "role": "user", "content": "ext 1" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "ext thought", "signature": foreign_unknown_sig },
                    { "type": "text", "text": "ext ans" }
                ]},
                { "role": "user", "content": "ext 2" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "issued thought", "signature": genuine_sig },
                    { "type": "text", "text": "ok" }
                ]},
                { "role": "user", "content": "ext 3" }
            ]
        }),
    )
    .await;
    assert_eq!(st4, 200);
    {
        let hops = seen.lock().unwrap();
        assert_eq!(
            hops.len(),
            1,
            "subsequent turn must proactively re-sign known-foreign sig in 1 hop"
        );
        assert_eq!(
            extract_wire_thinking_signatures(&hops[0]),
            vec![pool_sig.clone(), genuine_sig.clone()],
            "must replace foreign block while keeping own genuine block untouched"
        );
    }
    seen.lock().unwrap().clear();

    // 4. Two-stage fallback: if upstream rejects even `pool_sig`, Pass 1 tries pool, Pass 2 strips
    //    all historical thinking blocks and still succeeds with 200!
    pool_accept.store(false, std::sync::atomic::Ordering::SeqCst);
    let brand_new_unknown = "EvUBGgyfeWS8IC1G_COMPAT_STAGE2_STRIP_FALLBACK".to_owned();
    let (st5, _) = exec_anthropic_json_or_sse(
        &runner,
        "compat-two-stage-fallback",
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "thinking": { "type": "enabled", "budget_tokens": 512 },
            "messages": [
                { "role": "user", "content": "s1" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "t1", "signature": brand_new_unknown },
                    { "type": "text", "text": "a1" }
                ]},
                { "role": "user", "content": "s2" }
            ]
        }),
    )
    .await;
    assert_eq!(st5, 200);
    {
        let hops = seen.lock().unwrap();
        assert_eq!(hops.len(), 3, "must run raw -> pool -> strip fallback");
        assert_eq!(
            extract_wire_thinking_signatures(&hops[0]),
            vec![brand_new_unknown]
        );
        assert_eq!(extract_wire_thinking_signatures(&hops[1]), vec![pool_sig]);
        assert!(extract_wire_thinking_signatures(&hops[2]).is_empty());
    }

    server.abort();
}
