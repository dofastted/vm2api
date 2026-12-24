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
async fn run(repair: bool, reject_always: bool) -> (u16, Vec<String>) {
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
    let fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "compatibility": { "preserve_thinking_signatures": true },
            "failover": { "signature_repair": repair },
            "anthropic": { "official_cc_passthrough_enabled": false }
        }),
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
            request_id: CompactString::from(format!("req-sig-{repair}-{reject_always}")),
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
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await;
    server.abort();
    let Ok(UnifiedExecutionOutcome::Immediate(response)) = outcome else {
        panic!("expected an immediate response");
    };
    let bodies = seen.lock().unwrap().clone();
    (response.status.as_u16(), bodies)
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
