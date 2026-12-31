use super::agent_sessions_billing::{
    AgentSessionBillingCtx, AgentSessionExtraBilling, AgentSessionExtraBillingObserver,
    AgentSessionOutcomeRecorder, agent_stream_initial_first_chunk_ms,
    build_agent_session_body_stream,
};
use super::unified_http::{
    PreCommitRace, PreCommitTail, canonical_from_rendered, race_pre_commit_keepalive,
};
use super::ws_codec::{
    CodexWindow, WsConnectionReplay, WsTurnObserver, decode_ws_response_create_frame,
    is_ws_protocol_warmup, normalize_ws_responses_input, peek_ws_control_frame_kind,
    response_interrupt_accepted_frame, ws_extract_request_defaults, ws_frame_body_session_fields,
    ws_http_error_to_frame, ws_rendered_error_frame,
};
use super::ws_session::{remember_ws_turn_replay, resolve_ws_turn_replay};
use super::*;
use axum::body::Body;
use bytes::Bytes;
use compact_str::CompactString;
use gateway_ir::CanonicalStreamError;
use gateway_proto::wire::error_localize::write_error_as;
use gateway_store::{ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, UsageLogRow};
use gateway_upstream::{
    AgentSessionStreamEvent, AgentSessionTerminalUsage, DebugResponseCapture, LeaseGuard,
    ResolvedRequestLog,
};
use http_body_util::BodyExt;
use scheduler_proto::{AcquireRequest, ApiKeyScope, ModelFamily};
use std::time::Instant;

#[test]
fn is_agent_sessions_request_normalizes_dot_segments_and_rejects_non_canonical_shapes() {
    for raw in [
        "/v1/agent/sessions",
        "/agent/sessions",
        "/v1/agent/sessions?foo=bar",
        "/v1/./agent/sessions",
        "/v1/foo/../agent/sessions",
        "/%2e/agent/sessions",
        "/a/%2e%2e/agent/sessions",
        "/%2e/v1/./foo/../agent/sessions?x=1",
    ] {
        let uri: http::Uri = raw.parse().unwrap();
        assert!(
            is_agent_sessions_request(&Method::POST, &uri),
            "expected {raw} to match Agent Sessions"
        );
        assert!(
            !is_agent_sessions_request(&Method::GET, &uri),
            "expected GET {raw} not to match"
        );
    }
    for raw in [
        "/v1/agent/sessions/",
        "/agent/sessions/",
        "/v1/Agent/Sessions",
        "/v1/agent/sessions/extra",
        "/v1/messages",
    ] {
        let uri: http::Uri = raw.parse().unwrap();
        assert!(
            !is_agent_sessions_request(&Method::POST, &uri),
            "expected {raw} NOT to match Agent Sessions"
        );
    }
}

struct NoopAgentOutcomeRecorder;

#[async_trait::async_trait]
impl AgentSessionOutcomeRecorder for NoopAgentOutcomeRecorder {
    async fn record_outcome(
        &self,
        _status: u16,
        _usage: Option<&AgentSessionTerminalUsage>,
        _extra: Option<&AgentSessionExtraBilling>,
        _error_code: Option<&str>,
        _error_message: Option<&str>,
        _response_capture: Option<DebugResponseCapture>,
    ) {
    }
}

fn boot_single_vm_engine(node_key: &str) -> Arc<SchedulerEngine> {
    let eng = Arc::new(SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    eng.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-proxy-test"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            pools: vec![scheduler_proto::PoolConfig {
                id: CompactString::const_new("pool_agent"),
                members: vec![scheduler_proto::PoolMemberConfig {
                    node_key: CompactString::from(node_key),
                    node_type: scheduler_proto::NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm1"),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            nodes: vec![scheduler_proto::BackendNodeConfig {
                node_key: CompactString::from(node_key),
                node_type: scheduler_proto::NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm1"),
                provider: scheduler_proto::Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
                weight_tier: 8,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: scheduler_proto::NodeCapacityConfig {
                    max_concurrency: 4,
                    max_rpm: Some(100),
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
            ..Default::default()
        },
        ..Default::default()
    });
    eng
}

#[tokio::test]
async fn agent_sessions_stream_ttft_records_first_chunk_not_total_duration() {
    let node_key = "claude_vm:vm1";
    let eng = boot_single_vm_engine(node_key);
    let acq = eng
        .acquire(AcquireRequest {
            request_id: CompactString::const_new("req-agent-ttft-1"),
            origin_pool_id: CompactString::const_new("pool_agent"),
            model: CompactString::const_new("claude-sonnet-4"),
            model_family: ModelFamily::Claude,
            session_id: CompactString::const_new("s-agent-ttft-1"),
            api_key_scope: ApiKeyScope {
                api_key_id: CompactString::const_new("key-1"),
                allowed_pool_ids: vec![CompactString::const_new("pool_agent")],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let guard = LeaseGuard::with_node(
        Arc::clone(&eng),
        acq.lease_id.clone(),
        acq.selected_node.node_key.clone(),
    );
    let _ = guard.commit();

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let inflight = handover.track_request();
    let conc_permit = ConcurrencyPermit::new("key-1", "slot-1", None);
    let started_at = Instant::now();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);

    let producer = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        tx.send(AgentSessionStreamEvent::Chunk(Bytes::from_static(
            b"data: {\"type\":\"assistant\"}\n\n",
        )))
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(140)).await;
        tx.send(AgentSessionStreamEvent::TerminalUsage(
            AgentSessionTerminalUsage {
                input_tokens: 100,
                output_tokens: 50,
                ..Default::default()
            },
        ))
        .await
        .unwrap();
        tx.send(AgentSessionStreamEvent::Chunk(Bytes::from_static(
            b"data: {\"type\":\"result\"}\n\n",
        )))
        .await
        .unwrap();
    });

    let first_event = rx.recv().await;
    let initial_first_chunk_ms =
        agent_stream_initial_first_chunk_ms(first_event.as_ref(), started_at);
    let body = build_agent_session_body_stream(
        rx,
        first_event,
        initial_first_chunk_ms,
        guard,
        None,
        inflight,
        conc_permit,
        NoopAgentOutcomeRecorder,
        started_at,
        None,
        200,
    );
    let collected = body.collect().await.unwrap().to_bytes();
    assert!(!collected.is_empty());
    producer.await.unwrap();

    let q = eng
        .node_quality(node_key)
        .expect("terminal usage must report node quality");
    let ttft = q
        .ttft_ms
        .expect("first chunk arrival must record a positive TTFT sample");
    assert!(
        ttft < 90.0,
        "ttft_ms ({ttft}ms) must reflect first Chunk delay (~20ms), not total stream duration (~160ms)"
    );
}

#[tokio::test]
async fn agent_sessions_stream_without_chunk_does_not_fabricate_ttft_from_total_duration() {
    let node_key = "claude_vm:vm1";
    let eng = boot_single_vm_engine(node_key);
    let acq = eng
        .acquire(AcquireRequest {
            request_id: CompactString::const_new("req-agent-ttft-2"),
            origin_pool_id: CompactString::const_new("pool_agent"),
            model: CompactString::const_new("claude-sonnet-4"),
            model_family: ModelFamily::Claude,
            session_id: CompactString::const_new("s-agent-ttft-2"),
            api_key_scope: ApiKeyScope {
                api_key_id: CompactString::const_new("key-2"),
                allowed_pool_ids: vec![CompactString::const_new("pool_agent")],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let guard = LeaseGuard::with_node(
        Arc::clone(&eng),
        acq.lease_id.clone(),
        acq.selected_node.node_key.clone(),
    );
    let _ = guard.commit();

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let inflight = handover.track_request();
    let conc_permit = ConcurrencyPermit::new("key-2", "slot-1", None);
    let started_at = Instant::now();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);

    let producer = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        tx.send(AgentSessionStreamEvent::TerminalUsage(
            AgentSessionTerminalUsage {
                input_tokens: 10,
                output_tokens: 0,
                ..Default::default()
            },
        ))
        .await
        .unwrap();
    });

    let first_event = rx.recv().await;
    let initial_first_chunk_ms =
        agent_stream_initial_first_chunk_ms(first_event.as_ref(), started_at);
    let body = build_agent_session_body_stream(
        rx,
        first_event,
        initial_first_chunk_ms,
        guard,
        None,
        inflight,
        conc_permit,
        NoopAgentOutcomeRecorder,
        started_at,
        None,
        200,
    );
    let _ = body.collect().await.unwrap();
    producer.await.unwrap();

    let q = eng
        .node_quality(node_key)
        .expect("terminal usage must record sample");
    assert_eq!(q.samples, 1);
    assert_eq!(
        q.ttft_ms, None,
        "stream with TerminalUsage and no prior Chunk must not fabricate TTFT from total duration"
    );
}

fn test_plan(frame: &'static [u8]) -> gateway_upstream::PreCommitKeepalivePlan {
    gateway_upstream::PreCommitKeepalivePlan {
        delay: std::time::Duration::from_millis(50_000),
        interval: std::time::Duration::from_millis(10_000),
        frame: Bytes::from_static(frame),
        committed: Arc::default(),
    }
}

async fn drain(mut rx: tokio::sync::mpsc::Receiver<Bytes>) -> Vec<Bytes> {
    let mut out = Vec::new();
    while let Some(b) = rx.recv().await {
        out.push(b);
    }
    out
}

#[tokio::test(start_paused = true)]
async fn pre_commit_keepalive_keeps_real_status_for_failures_before_the_delay() {
    let task = tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(45_000)).await;
        429u16
    });
    match race_pre_commit_keepalive(task, test_plan(b": keepalive\n\n"), |_| {
        PreCommitTail::Bytes(Bytes::new())
    })
    .await
    {
        PreCommitRace::Early(Ok(status)) => assert_eq!(status, 429),
        _ => panic!("a failure inside the delay must stay a real HTTP status"),
    }
}

#[tokio::test(start_paused = true)]
async fn pre_commit_keepalive_outlives_the_55s_cap_and_streams_the_tail() {
    let task = tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(170_000)).await;
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]}}]}\n\n"
    });
    let frame = gateway_proto::GEMINI_SSE_KEEPALIVE_FRAME;
    let started = tokio::time::Instant::now();
    let PreCommitRace::Committed(rx) = race_pre_commit_keepalive(
        task,
        test_plan(frame),
        |res: Result<&'static str, tokio::task::JoinError>| {
            PreCommitTail::Bytes(Bytes::from_static(res.unwrap().as_bytes()))
        },
    )
    .await
    else {
        panic!("past the delay the stream must be committed");
    };
    assert_eq!(started.elapsed(), std::time::Duration::from_millis(50_000));
    let chunks = drain(rx).await;
    let (beats, tail) = chunks.split_at(chunks.len() - 1);
    assert!(beats.len() >= 12, "beats={}", beats.len());
    assert!(beats.iter().all(|b| &b[..] == frame));
    assert!(
        !beats.iter().any(|b| b.starts_with(b":")),
        "Gemini never gets SSE comments"
    );
    assert!(tail[0].starts_with(b"data: {\"candidates\""));
    assert!(started.elapsed() >= std::time::Duration::from_millis(170_000));
}

#[tokio::test(start_paused = true)]
async fn pre_commit_keepalive_client_disconnect_aborts_the_unified_task() {
    struct Flag(Arc<AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Flag(Arc::clone(&dropped));
    let task = tokio::spawn(async move {
        let _guard = guard;
        tokio::time::sleep(std::time::Duration::from_millis(600_000)).await;
    });
    let PreCommitRace::Committed(mut rx) =
        race_pre_commit_keepalive(task, test_plan(b"event: ping\ndata: {}\n\n"), |_| {
            PreCommitTail::Bytes(Bytes::new())
        })
        .await
    else {
        panic!("expected commit");
    };
    assert!(rx.recv().await.is_some());
    drop(rx);
    tokio::time::sleep(std::time::Duration::from_millis(11_000)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        dropped.load(Ordering::SeqCst),
        "dropping the client body must abort the unified task (lease release)"
    );
}

#[tokio::test(start_paused = true)]
async fn pre_commit_keepalive_stream_tail_propagates_client_disconnect_immediately() {
    let (body_tx, body_rx) = tokio::sync::mpsc::channel::<Bytes>(4);
    let task = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60_000)).await;
        body_rx
    });
    let PreCommitRace::Committed(mut rx) =
        race_pre_commit_keepalive(task, test_plan(b"event: ping\ndata: {}\n\n"), |res| {
            PreCommitTail::Stream(res.unwrap())
        })
        .await
    else {
        panic!("expected commit");
    };
    assert!(rx.recv().await.is_some());
    tokio::time::advance(std::time::Duration::from_millis(15_000)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    drop(rx);
    tokio::time::timeout(std::time::Duration::from_millis(50), body_tx.closed())
        .await
        .expect("client disconnect must close upstream body_rx immediately without waiting for next chunk");
}

#[test]
fn committed_failure_is_reencoded_as_protocol_sse_error_with_original_code() {
    let rendered = write_error_as(
        WireProtocol::Anthropic,
        &CanonicalStreamError {
            code: CompactString::const_new("first_byte_timeout"),
            message: "native first byte timed out".to_owned(),
            status: 504,
            retryable: true,
            is_context_length_exceeded: false,
        },
    );
    let canonical = canonical_from_rendered(WireProtocol::Anthropic, &rendered);
    assert_eq!(canonical.status, 504);
    assert_eq!(canonical.code.as_str(), "first_byte_timeout");
    let sse = gateway_upstream::encode_pre_commit_stream_error(
        &InboundEndpointKind::AnthropicMessages,
        "",
        canonical,
    );
    let text = String::from_utf8(sse.to_vec()).unwrap();
    assert!(text.starts_with("event: error\n"), "{text}");
    assert!(text.contains("\"type\":\"timeout_error\""), "{text}");
    assert!(text.contains("native first byte timed out"), "{text}");

    let gem = write_error_as(
        WireProtocol::Gemini,
        &CanonicalStreamError {
            code: CompactString::const_new("gemini_quota_exhausted"),
            message: "quota".to_owned(),
            status: 429,
            retryable: true,
            is_context_length_exceeded: false,
        },
    );
    let canonical = canonical_from_rendered(WireProtocol::Gemini, &gem);
    let sse = gateway_upstream::encode_pre_commit_stream_error(
        &InboundEndpointKind::Gemini {
            path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse".to_owned(),
        },
        "",
        canonical,
    );
    let text = String::from_utf8(sse.to_vec()).unwrap();
    assert!(text.starts_with("data: {\"error\""), "{text}");
    assert!(text.contains("\"code\":429"), "{text}");
    assert!(text.contains("RESOURCE_EXHAUSTED"), "{text}");

    for kind in [
        InboundEndpointKind::OpenAiChatCompletions,
        InboundEndpointKind::OpenAiResponsesHttp,
    ] {
        let sse = gateway_upstream::encode_pre_commit_stream_error(
            &kind,
            "",
            CanonicalStreamError {
                code: CompactString::const_new("upstream_timeout"),
                message: "t".to_owned(),
                status: 504,
                retryable: true,
                is_context_length_exceeded: false,
            },
        );
        let text = String::from_utf8(sse.to_vec()).unwrap();
        assert!(text.contains("upstream_timeout"), "{kind:?}: {text}");
        assert!(
            !text.contains("[DONE]"),
            "{kind:?}: errored stream must not end with [DONE]"
        );
    }
}

#[test]
fn pre_commit_keepalive_plan_covers_streams_only_and_never_gemini_json_arrays() {
    let routing = json!({});
    let headers = http::HeaderMap::new();
    let body = br#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
    let plan = gateway_upstream::plan_pre_commit_keepalive(
        &InboundEndpointKind::AnthropicMessages,
        &headers,
        body,
        &routing,
        false,
    )
    .expect("anthropic stream gets keepalive");
    assert_eq!(plan.delay, std::time::Duration::from_millis(50_000));
    assert_eq!(
        &plan.frame[..],
        b"event: ping\ndata: {\"type\":\"ping\"}\n\n"
    );
    assert!(
        gateway_upstream::plan_pre_commit_keepalive(
            &InboundEndpointKind::AnthropicMessages,
            &headers,
            body,
            &routing,
            true,
        )
        .is_none(),
        "panel diagnostics keep their own deadline contract"
    );
    let non_stream = br#"{"model":"claude-sonnet-4-6","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
    assert!(
        gateway_upstream::plan_pre_commit_keepalive(
            &InboundEndpointKind::AnthropicMessages,
            &headers,
            non_stream,
            &routing,
            false,
        )
        .is_none()
    );
    let gem_body = br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
    let sse = gateway_upstream::plan_pre_commit_keepalive(
        &InboundEndpointKind::Gemini {
            path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse".to_owned(),
        },
        &headers,
        gem_body,
        &routing,
        false,
    )
    .expect("gemini alt=sse gets the empty-candidate frame");
    assert_eq!(&sse.frame[..], gateway_proto::GEMINI_SSE_KEEPALIVE_FRAME);
    assert!(
        gateway_upstream::plan_pre_commit_keepalive(
            &InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent".to_owned(),
            },
            &headers,
            gem_body,
            &routing,
            false,
        )
        .is_none(),
        "JSON-array Gemini streams have no legal heartbeat"
    );
    let disabled = json!({"failover": {"stream_keepalive_ms": 0}});
    assert!(
        gateway_upstream::plan_pre_commit_keepalive(
            &InboundEndpointKind::AnthropicMessages,
            &headers,
            body,
            &disabled,
            false,
        )
        .is_none()
    );
}

#[test]
fn ws_control_frame_peek_detects_control_without_dom_parse() {
    assert_eq!(
        peek_ws_control_frame_kind(br#"{"type":"ping"}"#).as_deref(),
        Some("ping")
    );
    assert_eq!(
        peek_ws_control_frame_kind(br#"{"type":"response.cancel","response_id":"r1"}"#).as_deref(),
        Some("response.cancel")
    );
    assert_eq!(
        peek_ws_control_frame_kind(br#"{"type":"interrupt"}"#).as_deref(),
        Some("interrupt")
    );
    assert_eq!(
        peek_ws_control_frame_kind(
            br#"{"type":"response.create","model":"gpt-5.4","input":[{"role":"user","content":"big payload"}]}"#
        ),
        None
    );
}

#[test]
fn interrupt_finishes_once_and_preserves_only_done_items() {
    let mut observer = WsTurnObserver::default();
    observer.observe_frame_str(r#"{"type":"response.created","response":{"id":"resp_1"}}"#);
    observer.observe_frame_str(r#"{"type":"response.output_item.done","item":{"id":"done"}}"#);
    observer.observe_frame_str(r#"{"type":"response.output_item.added","item":{"id":"partial"}}"#);
    let frame: serde_json::Value = serde_json::from_str(&observer.interrupt().unwrap()).unwrap();
    assert_eq!(frame["type"], "response.incomplete");
    assert_eq!(frame["response"]["id"], "resp_1");
    assert_eq!(
        frame["response"]["incomplete_details"]["reason"],
        "interrupted"
    );
    assert_eq!(frame["response"]["output"], json!([{"id":"done"}]));
    assert!(observer.should_remember());
    assert!(observer.interrupt().is_none());
    let mut finished = WsTurnObserver::default();
    finished.observe_frame_str(r#"{"type":"response.completed"}"#);
    assert!(finished.interrupt().is_none());

    assert!(frame["response"].get("usage").is_none());
    let mut with_usage = WsTurnObserver::default();
    with_usage.observe_frame_str(
        r#"{"type":"response.in_progress","response":{"id":"resp_u","usage":{"input_tokens":50,"output_tokens":12}}}"#,
    );
    let fallback_u: serde_json::Value =
        serde_json::from_str(&with_usage.interrupt().unwrap()).unwrap();
    assert_eq!(fallback_u["response"]["usage"]["input_tokens"], 50);
    assert_eq!(fallback_u["response"]["usage"]["output_tokens"], 12);
}

#[test]
fn ws_control_frame_peek_also_detects_response_interrupt() {
    assert_eq!(
        peek_ws_control_frame_kind(
            br#"{"type":"response.interrupt","previous_response_id":"resp_1","mode":"immediate"}"#
        )
        .as_deref(),
        Some("response.interrupt")
    );
    let ack = response_interrupt_accepted_frame(
        br#"{"type":"response.interrupt","previous_response_id":"resp_1","mode":"immediate"}"#,
    );
    assert_eq!(ack["type"], "response.interrupt.accepted");
    assert_eq!(ack["previous_response_id"], "resp_1");
    assert_eq!(ack["mode"], "immediate");
    assert!(ack.get("response_id").is_none());

    let ack2 =
        response_interrupt_accepted_frame(br#"{"type":"response.cancel","response_id":"resp_2"}"#);
    assert_eq!(ack2["type"], "response.interrupt.accepted");
    assert_eq!(ack2["response_id"], "resp_2");
    assert!(ack2.get("previous_response_id").is_none());
}

#[test]
fn ws_decode_response_create_enforces_type_stream_and_error_frame_contract() {
    let bad_json = decode_ws_response_create_frame(b"{not-json").unwrap_err();
    assert_eq!(bad_json["type"], "error");
    assert_eq!(bad_json["status"], 400);
    assert_eq!(bad_json["error"]["code"], "invalid_json");

    let non_obj = decode_ws_response_create_frame(b"[1,2,3]").unwrap_err();
    assert_eq!(non_obj["type"], "error");
    assert_eq!(non_obj["status"], 400);
    assert_eq!(non_obj["error"]["code"], "invalid_value");
    assert_eq!(non_obj["error"]["param"], "type");

    let wrong_type =
        decode_ws_response_create_frame(br#"{"type":"response.other","model":"gpt-5.4"}"#)
            .unwrap_err();
    assert_eq!(wrong_type["type"], "error");
    assert_eq!(wrong_type["status"], 400);
    assert_eq!(wrong_type["error"]["code"], "invalid_value");
    assert_eq!(wrong_type["error"]["param"], "type");

    let missing_type =
        decode_ws_response_create_frame(br#"{"model":"gpt-5.4","input":"hi"}"#).unwrap_err();
    assert_eq!(missing_type["type"], "error");
    assert_eq!(missing_type["error"]["code"], "invalid_value");

    let stream_false_flat = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","stream":false,"input":"hi"}"#,
    )
    .unwrap_err();
    assert_eq!(stream_false_flat["type"], "error");
    assert_eq!(stream_false_flat["status"], 400);
    assert_eq!(stream_false_flat["error"]["code"], "websocket_stream_false");
    assert_eq!(stream_false_flat["error"]["param"], "stream");

    let stream_false_nested = decode_ws_response_create_frame(
        br#"{"type":"response.create","response":{"model":"gpt-5.4","stream":false,"input":"hi"}}"#,
    )
    .unwrap_err();
    assert_eq!(stream_false_nested["type"], "error");
    assert_eq!(stream_false_nested["status"], 400);
    assert_eq!(
        stream_false_nested["error"]["code"],
        "websocket_stream_false"
    );
    assert_eq!(stream_false_nested["error"]["param"], "stream");

    let ok = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","input":"hello"}"#,
    )
    .unwrap();
    assert_eq!(ok.get("stream"), Some(&serde_json::Value::Bool(true)));
    assert!(ok.get("type").is_none());
}

#[test]
fn ws_protocol_warmup_checks_generate_false_and_store_not_true() {
    let warmup_default = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","generate":false,"input":"hi"}"#,
    )
    .unwrap();
    assert!(is_ws_protocol_warmup(&warmup_default));

    let warmup_store_false = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","generate":false,"store":false,"input":"hi"}"#,
    )
    .unwrap();
    assert!(is_ws_protocol_warmup(&warmup_store_false));

    let not_warmup_store_true = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","generate":false,"store":true,"input":"hi"}"#,
    )
    .unwrap();
    assert!(!is_ws_protocol_warmup(&not_warmup_store_true));

    let normal = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","input":"hi"}"#,
    )
    .unwrap();
    assert!(!is_ws_protocol_warmup(&normal));
}

fn codex_frame(window: u64) -> serde_json::Value {
    let thread = "01234567-89ab-7cde-8fab-0123456789ab";
    json!({
        "model": "gpt-5.4",
        "prompt_cache_key": thread,
        "client_metadata": {
            "thread_id": thread, "session_id": thread,
            "x-codex-window-id": format!("{thread}:{window}")
        },
        "input": [
            {"type":"additional_tools","role":"developer","tools":[]},
            {"type":"message","role":"developer","content":"developer instructions"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"new summary"}]}
        ]
    })
}

fn remember_codex_frame(
    replay: &mut WsConnectionReplay,
    from_store: bool,
    id: &str,
    body: &serde_json::Value,
    metadata: gateway_upstream::ResponseMetadata,
) {
    let map = body.as_object().unwrap();
    remember_ws_turn_replay(
        replay,
        from_store,
        id,
        body["input"].clone(),
        vec![json!({"type":"message","role":"assistant","content":id})],
        ws_frame_body_session_fields(map),
        ws_extract_request_defaults(map),
        Some("chain".to_owned()),
        false,
        CodexWindow::from_frame(map),
        metadata,
    );
}

#[test]
fn ws_local_codex_compaction_keeps_owner_and_replaces_only_implicit_history() {
    use gateway_upstream::{CodexResponseOwner, PreviousResponseStore, ResponseMetadata};
    let store = PreviousResponseStore::new();
    let owner = ResponseMetadata {
        api_key_id: "key".into(),
        root_session_id: Some("chain".into()),
        codex_owner: Some(CodexResponseOwner {
            node_key: "codex_vm:slot".into(),
            account_id: Some("account".into()),
            kernel_account: None,
        }),
        ..Default::default()
    };
    let resolve = |replay: &WsConnectionReplay, body: &mut serde_json::Value, account: &str| {
        resolve_ws_turn_replay(
            replay,
            &store,
            body.as_object_mut().unwrap(),
            false,
            "key",
            |_| Some(account.into()),
        )
    };
    for global in [false, true] {
        let mut replay = WsConnectionReplay::new(4, 65536);
        let mut old = codex_frame(0);
        old["input"] = json!("old transcript");
        old["instructions"] = json!("old instructions");
        if global {
            store.record_turn_with_metadata(
                "resp_old",
                vec![],
                vec![],
                vec![],
                Default::default(),
                Default::default(),
                Default::default(),
                owner.clone(),
                true,
            );
        }
        remember_codex_frame(&mut replay, global, "resp_old", &old, owner.clone());
        let mut body = codex_frame(1);
        let expected = body.clone();
        let err = resolve(&replay, &mut body, "other-account").unwrap_err();
        assert_eq!(err["error"]["code"], "previous_response_not_found");
        let resolved = resolve(&replay, &mut body, "account").unwrap();
        assert_eq!(body, expected);
        assert_eq!(resolved.ws_chain_session_id.as_deref(), Some("chain"));
        assert_eq!(resolved.metadata.as_ref(), Some(&owner));
        assert!(!resolved.used_prev_store_fallback);

        let mut retry = expected.clone();
        resolve(&replay, &mut retry, "account").unwrap();
        assert_eq!(retry, expected);
        remember_codex_frame(
            &mut replay,
            resolved.used_prev_store_fallback,
            "resp_new",
            &body,
            owner.clone(),
        );
        let mut delta = json!({"input":"continue"});
        let next = resolve(&replay, &mut delta, "account").unwrap();
        assert_eq!(next.metadata.as_ref(), Some(&owner));
        let items = delta["input"].as_array().unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(&items[..3], expected["input"].as_array().unwrap());
        assert_eq!(items[3]["content"], "resp_new");
        assert_eq!(items[4]["content"], "continue");
    }
}

#[test]
fn ws_codex_window_keeps_explicit_ids_warmups_and_ordinary_deltas() {
    use gateway_upstream::{PreviousResponseStore, ResponseMetadata};
    let store = PreviousResponseStore::new();
    let mut replay = WsConnectionReplay::new(4, 65536);
    let mut old = codex_frame(2);
    old["input"] = json!("original");
    remember_codex_frame(
        &mut replay,
        false,
        "resp_prev",
        &old,
        ResponseMetadata {
            api_key_id: "key".into(),
            ..Default::default()
        },
    );
    let resolve = |body: &mut serde_json::Value, warmup| {
        resolve_ws_turn_replay(
            &replay,
            &store,
            body.as_object_mut().unwrap(),
            warmup,
            "key",
            |_| None,
        )
    };
    let mut explicit = codex_frame(3);
    explicit["previous_response_id"] = json!("resp_prev");
    let mut single = codex_frame(3);
    single["input"] = json!([{"role":"user", "content":"continue"}]);
    let mut tool = codex_frame(3);
    tool["input"] = json!([{"type":"function_call_output","call_id":"call_1","output":"ok"}]);
    let mut missing = codex_frame(3);
    missing.as_object_mut().unwrap().remove("client_metadata");
    let mut different = codex_frame(3);
    different["client_metadata"] = json!({
        "thread_id": "01234567-89ab-7cde-8fab-0123456789ac",
        "x-codex-window-id": "01234567-89ab-7cde-8fab-0123456789ac:3"
    });
    for mut delta in [
        codex_frame(2),
        codex_frame(1),
        explicit,
        single,
        tool,
        missing,
        different,
    ] {
        resolve(&mut delta, false).unwrap();
        assert_eq!(delta["input"][0]["content"], "original");
        assert_eq!(delta["input"][1]["content"], "resp_prev");
    }
    let mut reset = codex_frame(3);
    reset["previous_response_id"] = json!(null);
    let mut warm = codex_frame(3);
    warm["generate"] = json!(false);
    for (mut new, warmup) in [(reset, false), (warm, true)] {
        let expected = new.clone();
        let result = resolve(&mut new, warmup).unwrap();
        assert!(result.metadata.is_none());
        assert_eq!(new, expected);
    }
}

#[test]
fn ws_compacted_history_replaces_previous_snapshot() {
    let mut replay = WsConnectionReplay::new(4, 65536);
    for kind in ["compaction", "compaction_summary"] {
        let summary = json!({"type":kind,"encrypted_content":"opaque-test"});
        replay.remember(
            "resp_c",
            json!([{"type":"message"},{"type":"compaction_trigger"}]),
            vec![summary.clone()],
            None,
            None,
            Some("chain".to_string()),
            false,
            Default::default(),
        );
        let mut body =
            json!({"input":[{"type":"additional_tools"},summary,{"type":"message","role":"user"}]});
        let expected = body.clone();
        let chain = replay
            .apply_to_turn(body.as_object_mut().unwrap(), false, |_| Ok(()))
            .unwrap();
        assert_eq!(chain.as_deref(), Some("chain"));
        assert_eq!(body, expected);
    }
}

#[test]
fn ws_connection_replay_handles_explicit_implicit_full_history_and_eviction() {
    let mut replay = WsConnectionReplay::new(2, 1024 * 1024);
    let mut defaults = serde_json::Map::new();
    defaults.insert("instructions".to_owned(), json!("Rule 1"));
    defaults.insert(
        "tools".to_owned(),
        json!([{"type":"function","name":"read_file","parameters":{"type":"object"}}]),
    );
    defaults.insert("tool_choice".to_owned(), json!("auto"));
    defaults.insert("parallel_tool_calls".to_owned(), json!(true));
    let mut sf = serde_json::Map::new();
    sf.insert("session_id".to_owned(), json!("sess_conn_1"));

    replay.remember(
        "resp_1",
        json!("Hello"),
        vec![json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hi!"}]})],
        Some(sf.clone()),
        Some(defaults.clone()),
        Some("chain_1".to_owned()),
        false,
        Default::default(),
    );

    let mut turn2_implicit = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","input":"Follow up"}"#,
    )
    .unwrap();
    let chain_sid = replay
        .apply_to_turn(&mut turn2_implicit, false, |_| Ok(()))
        .unwrap();
    assert_eq!(chain_sid.as_deref(), Some("chain_1"));
    assert_eq!(turn2_implicit["instructions"], "Rule 1");
    assert_eq!(turn2_implicit["tools"], defaults["tools"]);
    assert_eq!(turn2_implicit["tool_choice"], "auto");
    assert_eq!(turn2_implicit["parallel_tool_calls"], json!(true));
    assert_eq!(turn2_implicit["session_id"], "sess_conn_1");
    let items = turn2_implicit["input"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["content"], "Hello");
    assert_eq!(items[1]["role"], "assistant");
    assert_eq!(items[2]["content"], "Follow up");

    let mut turn2_explicit_completed = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_1","input":"Follow up"}"#,
    )
    .unwrap();
    let explicit_sid = replay
        .apply_to_turn(&mut turn2_explicit_completed, false, |_| Ok(()))
        .unwrap();
    assert_eq!(explicit_sid.as_deref(), Some("chain_1"));
    assert!(turn2_explicit_completed.get("instructions").is_none());
    assert_eq!(turn2_explicit_completed["tools"], defaults["tools"]);
    assert_eq!(turn2_explicit_completed["tool_choice"], "auto");
    assert_eq!(turn2_explicit_completed["parallel_tool_calls"], json!(true));
    assert_eq!(
        turn2_explicit_completed["input"].as_array().unwrap().len(),
        3
    );

    let mut full_resend = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","input":[{"type":"message","role":"user","content":"Hello"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hi!"}]},{"type":"message","role":"user","content":"Next"}]}"#,
    )
    .unwrap();
    replay
        .apply_to_turn(&mut full_resend, false, |_| Ok(()))
        .unwrap();
    assert_eq!(full_resend["input"].as_array().unwrap().len(), 3);

    let mut bad_prev = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_other_conn","input":"x"}"#,
    )
    .unwrap();
    let err = replay
        .apply_to_turn(&mut bad_prev, false, |_| Ok(()))
        .unwrap_err();
    assert_eq!(err["type"], "error");
    assert_eq!(err["status"], 400);
    assert_eq!(err["error"]["code"], "previous_response_not_found");

    replay.remember(
        "resp_warmup_1",
        json!([{"type":"message","role":"developer","content":"Dev rule"}]),
        Vec::new(),
        Some(sf),
        Some(defaults.clone()),
        Some("chain_w".to_owned()),
        true,
        Default::default(),
    );
    let mut after_warmup_omit = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_warmup_1","input":"Start"}"#,
    )
    .unwrap();
    replay
        .apply_to_turn(&mut after_warmup_omit, false, |_| Ok(()))
        .unwrap();
    assert_eq!(after_warmup_omit["instructions"], "Rule 1");
    assert_eq!(after_warmup_omit["tools"], defaults["tools"]);
    assert_eq!(after_warmup_omit["input"].as_array().unwrap().len(), 2);

    let mut after_warmup_cleared = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_warmup_1","instructions":"","input":"Start"}"#,
    )
    .unwrap();
    replay
        .apply_to_turn(&mut after_warmup_cleared, false, |_| Ok(()))
        .unwrap();
    assert_eq!(after_warmup_cleared["instructions"], "");
    assert_eq!(after_warmup_cleared["tools"], defaults["tools"]);

    for (id, input) in [("resp_2", "Two"), ("resp_3", "Three")] {
        replay.remember(
            id,
            json!(input),
            vec![],
            None,
            None,
            None,
            false,
            Default::default(),
        );
    }
    assert!(replay.resolve_explicit("resp_1").is_err());
    assert!(replay.resolve_explicit("resp_warmup_1").is_err());
    assert!(replay.resolve_explicit("resp_2").is_ok());
    assert!(replay.resolve_explicit("resp_3").is_ok());
}

#[test]
fn ws_connection_replay_never_self_evicts_oversized_latest_turn_or_duplicates_mutated_full_history()
{
    let mut replay = WsConnectionReplay::new(4, 128);
    let big_text = "x".repeat(512);
    replay.remember(
        "resp_big",
        json!([{"type":"message","role":"user","content":big_text}]),
        vec![
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}),
        ],
        None,
        None,
        Some("chain_big".to_owned()),
        false,
        Default::default(),
    );
    assert!(replay.resolve_explicit("resp_big").is_ok());

    let mut mutated_full = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","input":[{"type":"message","role":"user","content":"edited prefix"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]},{"type":"message","role":"user","content":"next"}]}"#,
    )
    .unwrap();
    replay
        .apply_to_turn(&mut mutated_full, false, |_| Ok(()))
        .unwrap();
    assert_eq!(mutated_full["input"].as_array().unwrap().len(), 3);
}

#[test]
fn ws_replay_checks_workspace_and_reconnect_warmup_key_before_expansion() {
    use gateway_upstream::{CodexResponseOwner, PreviousResponseStore, ResponseMetadata};
    let store = PreviousResponseStore::new();
    let mut local = WsConnectionReplay::new(4, 65536);
    let reconnect = WsConnectionReplay::new(4, 65536);
    let metadata = ResponseMetadata {
        api_key_id: "key-one".into(),
        root_session_id: Some("audio-home".into()),
        codex_owner: Some(CodexResponseOwner {
            node_key: "codex_vm:b".into(),
            account_id: Some("workspace-one".into()),
            kernel_account: None,
        }),
        input_audio: true,
        ..Default::default()
    };
    let id = "resp_borrowed";
    local.remember(
        id,
        json!("private"),
        vec![],
        None,
        None,
        None,
        false,
        metadata.clone(),
    );
    store.record_turn_with_metadata(
        id,
        vec![],
        vec![],
        vec![],
        Default::default(),
        Default::default(),
        Default::default(),
        metadata.clone(),
        true,
    );
    for (connection, key, workspace, warmup, explicit) in [
        (&local, "key-one", "workspace-two", false, true),
        (&local, "key-one", "workspace-two", false, false),
        (&reconnect, "key-two", "workspace-one", true, true),
    ] {
        let mut body = json!({"input":"next"});
        if explicit {
            body["previous_response_id"] = json!(id);
        }
        let before = body.clone();
        let error = resolve_ws_turn_replay(
            connection,
            &store,
            body.as_object_mut().unwrap(),
            warmup,
            key,
            |_| Some(workspace.into()),
        )
        .unwrap_err();
        assert_eq!(error["status"], 400);
        assert_eq!(error["error"]["code"], "previous_response_not_found");
        assert_eq!(body, before);
    }
    for connection in [&local, &reconnect] {
        let mut body = json!({"previous_response_id":id,"input":"next"});
        let resolved = resolve_ws_turn_replay(
            connection,
            &store,
            body.as_object_mut().unwrap(),
            true,
            "key-one",
            |vm| {
                assert_eq!(vm, "b");
                Some("workspace-one".into())
            },
        )
        .unwrap();
        assert_eq!(resolved.metadata.as_ref(), Some(&metadata));
    }
}

#[test]
fn ws_global_restore_replaces_local_chain_and_never_forwards_evicted_warmup() {
    use gateway_upstream::{CodexResponseOwner, PreviousResponseStore, ResponseMetadata};
    let store = PreviousResponseStore::new();
    let owner = |slot: &str| ResponseMetadata {
        api_key_id: "key".into(),
        root_session_id: Some(slot.into()),
        codex_owner: Some(CodexResponseOwner {
            node_key: format!("codex_vm:{slot}").into(),
            account_id: Some(slot.into()),
            kernel_account: None,
        }),
        ..Default::default()
    };
    let record = |id: &str, complete| {
        store.record_turn_with_metadata(
            id,
            vec![],
            vec![],
            vec![],
            Default::default(),
            Default::default(),
            Default::default(),
            owner("b"),
            complete,
        )
    };
    let resolve = |replay: &WsConnectionReplay, body: &mut serde_json::Value, warmup| {
        resolve_ws_turn_replay(
            replay,
            &store,
            body.as_object_mut().unwrap(),
            warmup,
            "key",
            |vm| Some(vm.into()),
        )
    };
    for (id, warmup) in [("resp_b2", false), ("resp_warmup_b2", true)] {
        let mut replay = WsConnectionReplay::new(4, 65536);
        replay.remember(
            "resp_a",
            json!("private A"),
            vec![],
            None,
            None,
            None,
            false,
            owner("a"),
        );
        record("resp_b", true);
        let mut body = json!({"previous_response_id":"resp_b", "input":"delta"});
        let restored = resolve(&replay, &mut body, warmup).unwrap();
        record(id, true);
        remember_ws_turn_replay(
            &mut replay,
            restored.used_prev_store_fallback,
            id,
            json!("delta"),
            vec![],
            None,
            None,
            restored.ws_chain_session_id,
            warmup,
            None,
            restored.metadata.unwrap(),
        );
        let mut next = json!({"input":"next"});
        let resolved = resolve(&replay, &mut next, false).unwrap();
        assert_eq!(resolved.metadata, Some(owner("b")));
        assert_eq!(next, json!({"previous_response_id":id, "input":"next"}));
        if warmup {
            record(id, false);
            for mut missing in [next, json!({"input":"next"})] {
                let error = resolve(&replay, &mut missing, false).unwrap_err();
                assert_eq!(error["status"], 400);
                assert_eq!(error["error"]["code"], "previous_response_not_found");
            }
        }
    }
}

#[test]
fn ws_reconnect_turn2_fallback_preserves_turn1_history_and_tools_on_turn3() {
    use gateway_ir::{FlatBlock, FlatItem, FlatRole};
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;
    use gateway_upstream::PreviousResponseStore;
    use std::collections::{BTreeMap, BTreeSet};

    let prev_store = PreviousResponseStore::new();
    let empty_headers = http::HeaderMap::new();

    let turn1_body = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","session_id":"sess_reconnect","tools":[{"type":"function","name":"lookup_weather","parameters":{"type":"object","properties":{}}}],"input":"Turn 1 secret context"}"#,
    )
    .unwrap();
    let turn1_bytes = serde_json::to_vec(&serde_json::Value::Object(turn1_body)).unwrap();
    let mut turn1_flat = OpenAiResponsesWireParser
        .parse(&turn1_bytes, &empty_headers)
        .unwrap();
    prev_store.expand_and_finalize(&mut turn1_flat);
    let mut turn1_items = turn1_flat.items.clone();
    turn1_items.push(FlatItem {
        turn_index: 1,
        role: FlatRole::Assistant,
        block: FlatBlock::Text {
            text: "Reply 1".to_owned(),
            signature: None,
            phase: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    let metadata = gateway_upstream::ResponseMetadata {
        api_key_id: "key-one".into(),
        root_session_id: Some("sess_reconnect".into()),
        ..Default::default()
    };
    prev_store.record_turn_with_metadata(
        "resp_1",
        turn1_flat.directives.clone(),
        turn1_items,
        turn1_flat.tools.clone(),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeMap::new(),
        metadata.clone(),
        true,
    );

    let mut replay_ws2 = WsConnectionReplay::new(32, 1024 * 1024);

    let mut turn2_body = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_1","input":"Turn 2 follow-up"}"#,
    )
    .unwrap();
    let res2 = resolve_ws_turn_replay(
        &replay_ws2,
        &prev_store,
        &mut turn2_body,
        false,
        "key-one",
        |_| None,
    )
    .expect("Turn 2 after WS reconnect must fall back to PreviousResponseStore");
    assert!(res2.used_prev_store_fallback);
    assert_eq!(res2.ws_chain_session_id.as_deref(), Some("sess_reconnect"));
    assert_eq!(turn2_body["previous_response_id"], "resp_1");

    let turn2_input_snapshot = turn2_body
        .get("input")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    let turn2_window = CodexWindow::from_frame(&turn2_body);
    let turn2_sf = ws_frame_body_session_fields(&turn2_body);
    let turn2_defaults = ws_extract_request_defaults(&turn2_body);
    let turn2_bytes = serde_json::to_vec(&serde_json::Value::Object(turn2_body)).unwrap();

    let mut turn2_flat = OpenAiResponsesWireParser
        .parse(&turn2_bytes, &empty_headers)
        .unwrap();
    assert!(prev_store.expand_and_finalize(&mut turn2_flat));
    let mut turn2_items = turn2_flat.items.clone();
    turn2_items.push(FlatItem {
        turn_index: turn2_items.last().map_or(0, |i| i.turn_index + 1),
        role: FlatRole::Assistant,
        block: FlatBlock::Text {
            text: "Reply 2".to_owned(),
            signature: None,
            phase: None,
        },
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: false,
    });
    prev_store.record_turn_with_metadata(
        "resp_2",
        turn2_flat.directives.clone(),
        turn2_items,
        turn2_flat.tools.clone(),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeMap::new(),
        metadata.clone(),
        true,
    );
    remember_ws_turn_replay(
        &mut replay_ws2,
        res2.used_prev_store_fallback,
        "resp_2",
        turn2_input_snapshot,
        vec![
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reply 2"}]}),
        ],
        turn2_sf,
        turn2_defaults,
        res2.ws_chain_session_id,
        false,
        turn2_window,
        metadata,
    );

    let mut turn3_body = decode_ws_response_create_frame(
        br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_2","input":"Turn 3 final question"}"#,
    )
    .unwrap();
    let res3 = resolve_ws_turn_replay(
        &replay_ws2,
        &prev_store,
        &mut turn3_body,
        false,
        "key-one",
        |_| None,
    )
    .expect("Turn 3 must resolve via PreviousResponseStore without dropping Turn 1");
    assert!(res3.used_prev_store_fallback);
    assert_eq!(res3.ws_chain_session_id.as_deref(), Some("sess_reconnect"));
    assert_eq!(turn3_body["previous_response_id"], "resp_2");

    let turn3_bytes = serde_json::to_vec(&serde_json::Value::Object(turn3_body)).unwrap();
    let mut turn3_flat = OpenAiResponsesWireParser
        .parse(&turn3_bytes, &empty_headers)
        .unwrap();
    assert!(prev_store.expand_and_finalize(&mut turn3_flat));

    let texts: Vec<&str> = turn3_flat
        .items
        .iter()
        .filter_map(|item| match &item.block {
            FlatBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            "Turn 1 secret context",
            "Reply 1",
            "Turn 2 follow-up",
            "Reply 2",
            "Turn 3 final question",
        ],
        "Turn 3 must preserve full Turn 1 + Turn 2 + Turn 3 conversation history"
    );
    assert_eq!(
        turn3_flat
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["lookup_weather"],
        "Turn 3 must preserve Turn 1 tools across WS reconnect"
    );
}

#[tokio::test]
async fn body_read_error_distinguishes_length_limit_413_from_stream_reset_400() {
    let len_err = axum::body::to_bytes(Body::from(vec![b'a'; 64]), 16)
        .await
        .expect_err("body exceeding limit must error");
    let resp_413 = body_read_error_response(WireProtocol::OpenAiResponses, len_err, 16);
    assert_eq!(resp_413.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = axum::body::to_bytes(resp_413.into_body(), 4096)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("limit: 16 bytes"));
    assert!(
        axum::body::to_bytes(Body::from(vec![b'a'; 16]), 16)
            .await
            .is_ok()
    );

    let io_err = axum::Error::new(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "early eof",
    ));
    let resp_400 = body_read_error_response(WireProtocol::OpenAiResponses, io_err, 16);
    assert_eq!(resp_400.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn ws_http_error_to_frame_formats_node_error_envelope() {
    let frame = ws_http_error_to_frame(
        429,
        br#"{"error":{"type":"rate_limit_error","code":"quota_exhausted","message":"over quota","param":"key","details":{"retry_after_sec":5}}}"#,
    );
    assert_eq!(frame["type"], "error");
    assert_eq!(frame["status"], 429);
    assert_eq!(frame["error"]["type"], "rate_limit_error");
    assert_eq!(frame["error"]["code"], "quota_exhausted");
    assert_eq!(frame["error"]["param"], "key");
    assert_eq!(frame["error"]["details"]["retry_after_sec"], 5);

    let fallback = ws_http_error_to_frame(502, b"plain upstream error");
    assert_eq!(fallback["type"], "error");
    assert_eq!(fallback["status"], 502);
    assert_eq!(fallback["error"]["code"], "upstream_error");
}

#[test]
fn agent_session_extra_billing_extracts_cache_ttl_speed_tier_and_web_search() {
    let inbound = json!({
        "model": "claude-sonnet-4-6",
        "cache_ttl": "1h",
        "speed": "fast",
        "service_tier": "priority"
    });
    let from_in = AgentSessionExtraBilling::from_inbound_json(&inbound);
    assert_eq!(from_in.cache_ttl, Some(gateway_proto::CacheTtl::OneHour));
    assert_eq!(from_in.speed.as_deref(), Some("fast"));
    assert_eq!(from_in.service_tier.as_deref(), Some("priority"));
    assert_eq!(from_in.upstream_service_tier, None);

    let mut observer = AgentSessionExtraBillingObserver::default();
    let ndjson = concat!(
        "{\"type\":\"assistant\",\"message\":{\"usage\":{\"cache_creation\":{\"ephemeral_5m_input_tokens\":200,\"ephemeral_1h_input_tokens\":800},\"service_tier\":\"standard\"}}}\n",
        "{\"type\":\"result\",\"subtype\":\"success\",\"usage\":{\"cache_ttl\":\"1h\",\"server_tool_use\":{\"web_search_requests\":3}}}\n"
    );
    for chunk in ndjson.as_bytes().chunks(29) {
        observer.observe_bytes(chunk);
    }
    observer.finish();
    assert_eq!(observer.extra.cache_creation_5m_tokens, 200);
    assert_eq!(observer.extra.cache_creation_1h_tokens, 800);
    assert_eq!(
        observer.extra.cache_ttl,
        Some(gateway_proto::CacheTtl::OneHour)
    );
    assert_eq!(observer.extra.web_search_requests, 3);
    assert_eq!(
        observer.extra.upstream_service_tier.as_deref(),
        Some("standard")
    );
}

#[test]
fn agent_session_model_usage_counts_each_cache_write_once() {
    let nested = json!({"ephemeral_5m_input_tokens":1000,"ephemeral_1h_input_tokens":2000});
    let catalog = PriceCatalog::new();
    for models in [
        json!({"a":{"cache_creation":nested}}),
        json!({"a":{"cacheCreation5mTokens":1000,"cacheCreation1hTokens":2000}}),
        json!({"a":{"cache_creation":nested,"cache_creation_5m_tokens":1000,"cache_creation_1h_tokens":2000}}),
        json!({"a":{"cacheCreation":{"ephemeral5mInputTokens":600},"cacheCreation5mTokens":500},
               "b":{"cache_creation_5m_tokens":400,"cacheCreation":{"ephemeral1hInputTokens":500},"cacheCreation1hTokens":2000}}),
    ] {
        let response = json!({"type":"result","modelUsage":models});
        let mut observer = AgentSessionExtraBillingObserver::default();
        for chunk in format!("data: {response}\n\n").as_bytes().chunks(17) {
            observer.observe_bytes(chunk);
        }
        observer.finish();
        for extra in [
            AgentSessionExtraBilling::from_response_json(&response),
            observer.extra,
        ] {
            let cost = catalog.calculate_cost(
                "claude-sonnet-4-6",
                &gateway_upstream::UnifiedPricingInput {
                    cache_creation_tokens: 3000,
                    cache_creation_5m_tokens: extra.cache_creation_5m_tokens,
                    cache_creation_1h_tokens: extra.cache_creation_1h_tokens,
                    ..Default::default()
                },
                1.0,
                0,
            );
            assert_eq!(cost.actual_cost, 0.01575, "{models}");
            assert_eq!(
                (
                    extra.cache_creation_5m_tokens,
                    extra.cache_creation_1h_tokens
                ),
                (1000, 2000)
            );
        }
    }
}

#[tokio::test]
async fn agent_session_billing_ctx_passes_extra_fields_and_writes_none_when_unpriced() {
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ConcurrencyPermit, DrainStats, FleetSnapshotStore, InflightMeta,
        RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, VmRuntimeRecord,
    };
    use gateway_upstream::{ApiDirectClient, CragUdsClient, FailoverRunner};
    use std::path::Path;
    use std::sync::Mutex;

    struct StubFleet;
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("none".into()))
        }
    }

    struct AllowLicense;
    impl CragLicenseVerifier for AllowLicense {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    #[derive(Default)]
    struct TestAuth {
        deltas: Mutex<Vec<BillingDelta>>,
    }
    #[async_trait::async_trait]
    impl AuthStore for TestAuth {
        async fn authenticate_api_key(
            &self,
            _: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok(None)
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot", None))
        }
        async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
            self.deltas.lock().unwrap().push(delta);
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestSink {
        rows: Mutex<Vec<UsageLogRow>>,
    }
    #[async_trait::async_trait]
    impl LogSink for TestSink {
        fn enqueue_usage(&self, row: UsageLogRow) {
            self.rows.lock().unwrap().push(row);
        }
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: std::time::Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    let engine = Arc::new(SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    let auth = Arc::new(TestAuth::default());
    let auth_dyn: Arc<dyn AuthStore> = auth.clone();
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet);
    let sink = Arc::new(TestSink::default());
    let sink_dyn: Arc<dyn LogSink> = sink.clone();
    let crag = Arc::new(CragUdsClient::new(
        std::env::temp_dir(),
        fleet.clone(),
        Arc::new(AllowLicense),
    ));
    let failover = Arc::new(FailoverRunner::new(
        engine.clone(),
        auth_dyn.clone(),
        fleet.clone(),
        sink_dyn.clone(),
        Arc::new(NoopPreDispatchGate),
        crag.clone(),
        Arc::new(ApiDirectClient::default()),
    ));
    let dp = GatewayDataPlane {
        engine,
        auth_store: auth_dyn,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: sink_dyn,
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };

    let ctx_priced = AgentSessionBillingCtx {
        dp: dp.clone(),
        request_id: CompactString::const_new("req-agent-priced"),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("key-agent-1"),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        requested_model: "claude-sonnet-4-6".to_owned(),
        public_session_id: "pub-1".to_owned(),
        kernel_session_id: "kern-1".to_owned(),
        vm_id: "vm-agent-1".to_owned(),
        account_id: Some("acct-1".to_owned()),
        stream: true,
        client_ip: None,
        user_agent: None,
        inbound_body: json!({ "model": "claude-sonnet-4-6", "cache_ttl": "1h" }),
        inbound_headers: http::HeaderMap::new(),
        outbound_body: None,
        log_cfg: ResolvedRequestLog::default(),
        started_at: Instant::now(),
    };
    let usage_priced = AgentSessionTerminalUsage {
        input_tokens: 1_000,
        output_tokens: 500,
        cache_read_tokens: 2_000,
        cache_creation_tokens: 1_000_000,
        model: Some("claude-sonnet-4-6".to_owned()),
        official_cost_usd: None,
        is_error: false,
        session_id: None,
        subtype: Some("success".to_owned()),
    };
    let extra_priced = AgentSessionExtraBilling {
        cache_creation_5m_tokens: 0,
        cache_creation_1h_tokens: 1_000_000,
        cache_ttl: Some(gateway_proto::CacheTtl::OneHour),
        speed: None,
        service_tier: Some("standard".to_owned()),
        upstream_service_tier: Some("standard".to_owned()),
        web_search_requests: 2,
    };
    ctx_priced
        .record_outcome(
            200,
            Some(&usage_priced),
            Some(&extra_priced),
            None,
            None,
            None,
        )
        .await;

    let ctx_unpriced = AgentSessionBillingCtx {
        dp,
        request_id: CompactString::const_new("req-agent-unpriced"),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("key-agent-1"),
            rate_multiplier: 1.0,
            ..Default::default()
        },
        requested_model: "unknown-agent-model-999".to_owned(),
        public_session_id: "pub-2".to_owned(),
        kernel_session_id: "kern-2".to_owned(),
        vm_id: "vm-agent-1".to_owned(),
        account_id: Some("acct-1".to_owned()),
        stream: false,
        client_ip: None,
        user_agent: None,
        inbound_body: json!({ "model": "unknown-agent-model-999" }),
        inbound_headers: http::HeaderMap::new(),
        outbound_body: None,
        log_cfg: ResolvedRequestLog::default(),
        started_at: Instant::now(),
    };
    let usage_unpriced = AgentSessionTerminalUsage {
        input_tokens: 500,
        output_tokens: 100,
        model: Some("unknown-agent-model-999".to_owned()),
        ..Default::default()
    };
    ctx_unpriced
        .record_outcome(200, Some(&usage_unpriced), None, None, None, None)
        .await;

    let mut capped = ctx_unpriced;
    capped.api_key.quota_requests = 1;
    capped.stream = true;
    let before = auth.deltas.lock().unwrap().len();
    capped
        .record_outcome(502, None, None, Some("agent_stream_incomplete"), None, None)
        .await;
    assert_eq!(auth.deltas.lock().unwrap().len(), before);
    capped
        .record_outcome(
            200,
            Some(&AgentSessionTerminalUsage::default()),
            None,
            None,
            None,
            None,
        )
        .await;
    {
        let deltas = auth.deltas.lock().unwrap();
        assert_eq!(deltas.len(), before + 1);
        assert_eq!(deltas.last().unwrap().requests, 1);
    }
    assert_eq!(sink.rows.lock().unwrap().len(), 4);
    let mut priced = ctx_priced;
    let mut usage = AgentSessionTerminalUsage {
        cache_creation_tokens: 3000,
        model: Some(priced.requested_model.clone()),
        ..Default::default()
    };
    let extra = AgentSessionExtraBilling::from_response_json(&json!({"modelUsage":{"a":{
        "cache_creation":{"ephemeral_5m_input_tokens":1000,"ephemeral_1h_input_tokens":2000},
        "cache_creation_5m_tokens":1000,"cache_creation_1h_tokens":2000
    }}}));
    for (i, (rate, official, expected)) in [
        (1.0, Some(0.50), 0.50),
        (1.5, Some(0.50), 0.75),
        (0.0, Some(0.50), 0.50),
        (0.0, None, 0.01575),
        (1.5, None, 0.023625),
    ]
    .into_iter()
    .enumerate()
    {
        priced.api_key.rate_multiplier = rate;
        priced.request_id = format!("priced-{i}").into();
        usage.official_cost_usd = official;
        let count = auth.deltas.lock().unwrap().len();
        priced
            .record_outcome(200, Some(&usage), Some(&extra), None, None, None)
            .await;
        let deltas = auth.deltas.lock().unwrap();
        let rows = sink.rows.lock().unwrap();
        assert_eq!(deltas.len(), count + 1);
        assert_eq!(rows.len(), 5 + i);
        let row = rows.last().unwrap();
        assert_eq!(deltas[count].requests, 1);
        assert_eq!(deltas[count].cost_usd, expected, "{rate} {official:?}");
        assert_eq!(row.actual_cost, Some(expected));
        assert_eq!(row.total_cost, Some(official.unwrap_or(0.01575)));
        assert_eq!(
            row.rate_multiplier,
            Some(if rate == 0.0 { 1.0 } else { rate })
        );
    }
    let rows = sink.rows.lock().unwrap();
    assert_eq!(rows.len(), 9);
    assert_eq!(rows[2].status, Some(502));
    assert_eq!(rows[3].status, Some(200));

    let r0 = &rows[0];
    assert_eq!(r0.cache_creation_1h_tokens, 1_000_000);
    assert_eq!(r0.cache_creation_5m_tokens, 0);
    assert_eq!(r0.web_search_requests, 2);
    assert!(r0.web_search_cost.unwrap_or(0.0) > 0.0);
    assert!(r0.cache_creation_cost.unwrap_or(0.0) > 5.5);
    assert!(r0.total_cost.is_some());
    assert!(r0.actual_cost.is_some());
    assert_eq!(r0.upstream_service_tier.as_deref(), Some("standard"));

    let r1 = &rows[1];
    assert_eq!(r1.input_cost, None);
    assert_eq!(r1.output_cost, None);
    assert_eq!(r1.cache_read_cost, None);
    assert_eq!(r1.cache_creation_cost, None);
    assert_eq!(r1.web_search_cost, None);
    assert_eq!(r1.total_cost, None);
    assert_eq!(r1.actual_cost, None);
    assert_eq!(r1.pricing_model.as_deref(), Some("unpriced"));
}

#[test]
fn ws_connection_replay_recognizes_tool_search_call_as_prior_assistant_turn() {
    let user_turn = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"find docs tool"}]});
    let search_call = json!({
        "type": "tool_search_call",
        "id": "tsc_1",
        "call_id": "call_ts_1",
        "execution": "client",
        "status": "completed",
        "arguments": {"query": "docs"}
    });
    let search_output = json!({
        "type": "tool_search_output",
        "call_id": "call_ts_1",
        "execution": "client",
        "status": "completed",
        "tools": [{"type": "function", "name": "resolve_docs"}]
    });

    let mut replay = WsConnectionReplay::new(4, 65536);
    replay.remember(
        "resp_ts_1",
        json!([user_turn]),
        vec![search_call.clone()],
        None,
        None,
        Some("chain_ts".to_owned()),
        false,
        Default::default(),
    );

    let mut full_history_turn2 = decode_ws_response_create_frame(
        &serde_json::to_vec(&json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "input": [user_turn, search_call, search_output]
        }))
        .unwrap(),
    )
    .unwrap();
    replay
        .apply_to_turn(&mut full_history_turn2, false, |_| Ok(()))
        .unwrap();
    assert_eq!(
        full_history_turn2["input"].as_array().unwrap().len(),
        3,
        "full history containing tool_search_call must not be double-prepended"
    );

    let mut delta_turn2 = decode_ws_response_create_frame(
        &serde_json::to_vec(&json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "input": [search_output]
        }))
        .unwrap(),
    )
    .unwrap();
    let chain = replay
        .apply_to_turn(&mut delta_turn2, false, |_| Ok(()))
        .unwrap();
    assert_eq!(chain.as_deref(), Some("chain_ts"));
    let expanded = delta_turn2["input"].as_array().unwrap();
    assert_eq!(expanded.len(), 3);
    assert_eq!(expanded[1]["type"], "tool_search_call");
    assert_eq!(expanded[2]["type"], "tool_search_output");
}

#[test]
fn ws_retry_after_only_carries_one_bounded_numeric_hint() {
    use http::{HeaderMap, HeaderValue, StatusCode};
    let make = |status, values: &[&str]| {
        let mut headers = HeaderMap::new();
        for v in values {
            headers.append(http::header::RETRY_AFTER, HeaderValue::from_str(v).unwrap());
        }
        ws_rendered_error_frame(&gateway_proto::wire::RenderedClientResponse {
            status,
            headers,
            body: bytes::Bytes::from_static(br#"{"error":{"code":"overloaded","message":"busy"}}"#),
        })
    };
    assert_eq!(
        make(StatusCode::TOO_MANY_REQUESTS, &["12"])["headers"]["retry-after"],
        "12"
    );
    assert_eq!(
        make(StatusCode::SERVICE_UNAVAILABLE, &["605100"])["headers"]["retry-after"],
        "605100"
    );
    assert!(
        make(StatusCode::TOO_MANY_REQUESTS, &["0"])
            .get("headers")
            .is_none()
    );
    assert!(
        make(StatusCode::TOO_MANY_REQUESTS, &["605101"])
            .get("headers")
            .is_none()
    );
    assert!(
        make(StatusCode::TOO_MANY_REQUESTS, &["12", "34"])
            .get("headers")
            .is_none()
    );
    assert!(
        make(StatusCode::BAD_GATEWAY, &["12"])
            .get("headers")
            .is_none()
    );
    assert!(
        make(
            StatusCode::TOO_MANY_REQUESTS,
            &["Wed, 21 Oct 2026 07:28:00 GMT"]
        )
        .get("headers")
        .is_none()
    );
}

#[test]
fn normalize_ws_responses_input_borrows_arrays_without_cloning() {
    let arr = serde_json::json!([{ "type": "message", "role": "user", "content": "hi" }]);
    let norm = normalize_ws_responses_input(Some(&arr));
    assert!(matches!(norm, std::borrow::Cow::Borrowed(_)));
    assert_eq!(norm.len(), 1);
    let txt = serde_json::json!("hello");
    let norm_txt = normalize_ws_responses_input(Some(&txt));
    assert!(matches!(norm_txt, std::borrow::Cow::Owned(_)));
    assert_eq!(norm_txt.len(), 1);
}
