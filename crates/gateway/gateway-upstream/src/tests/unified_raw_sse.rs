use super::*;
use scheduler_proto::SystemPromptMode;

const MESSAGE_START: &[u8] = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_raw\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":100,\"output_tokens\":0}},\"raw_marker\":\"raw-sse-regression\"}\n\n";
const MESSAGE_END: &[u8] = b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

fn raw_sse_runner(
    url: String,
    delivery_mode: SseMode,
    native_handoff: bool,
) -> (
    FailoverRunner,
    Arc<SchedulerEngine>,
    Arc<MockAuthStore>,
    Arc<MockLogSink>,
) {
    raw_sse_runner_with_gate(
        url,
        delivery_mode,
        native_handoff,
        Arc::new(NoopPreDispatchGate),
    )
}

fn raw_sse_runner_with_gate(
    url: String,
    delivery_mode: SseMode,
    native_handoff: bool,
    gate: Arc<dyn PreDispatchGate>,
) -> (
    FailoverRunner,
    Arc<SchedulerEngine>,
    Arc<MockAuthStore>,
    Arc<MockLogSink>,
) {
    endpoint_runner(url, delivery_mode, native_handoff, gate, None, false)
}

fn endpoint_runner(
    url: String,
    delivery_mode: SseMode,
    native_handoff: bool,
    gate: Arc<dyn PreDispatchGate>,
    body_policy: Option<serde_json::Value>,
    preserve_signatures: bool,
) -> (
    FailoverRunner,
    Arc<SchedulerEngine>,
    Arc<MockAuthStore>,
    Arc<MockLogSink>,
) {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("api_endpoint:ep1"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ep1"),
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
                system_prompt_mode: SystemPromptMode::Passthrough,
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("api_endpoint:ep1"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep1"),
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
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let mut fleet = MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": {"claude_code_only": false},
            "failover": {"stream_keepalive_ms": 120}
        }),
        ..Default::default()
    };
    if preserve_signatures {
        fleet.routing_raw["compatibility"]["preserve_thinking_signatures"] = true.into();
    }
    fleet.endpoints.insert(
        "ep1".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: url,
            api_key: "sk-test".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            body_policy,
            enabled: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let auth = Arc::new(MockAuthStore::default());
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        auth.clone(),
        Arc::clone(&fleet),
        logs.clone(),
        gate,
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            delivery_mode,
            native_handoff_v1: native_handoff,
            stream_channel_capacity: 8,
            max_accounts_per_request: 1,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );
    (runner, engine, auth, logs)
}

async fn gated_endpoint(
    first_chunk: Bytes,
) -> (String, mpsc::Sender<Bytes>, tokio::task::JoinHandle<()>) {
    gated_encoded_endpoint(first_chunk, false).await
}

async fn gated_encoded_endpoint(
    first_chunk: Bytes,
    gzip: bool,
) -> (String, mpsc::Sender<Bytes>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel::<Bytes>(2);
    tx.send(first_chunk).await.unwrap();
    let rx = Arc::new(Mutex::new(Some(rx)));
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let service = service_fn(move |request: Request<Incoming>| {
            let rx = rx.lock().unwrap().take().unwrap();
            async move {
                request.into_body().collect().await.unwrap();
                let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                    rx.recv()
                        .await
                        .map(|chunk| (Ok::<_, Infallible>(Frame::data(chunk)), rx))
                });
                let mut response = Response::builder().header("content-type", "text/event-stream");
                if gzip {
                    response = response.header("content-encoding", "gzip");
                }
                Ok::<_, Infallible>(response.body(StreamBody::new(stream)).unwrap())
            }
        });
        let _ = hyper_http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });
    (format!("http://{addr}"), tx, server)
}

fn raw_request(request_id: &str) -> UnifiedRequestContext {
    UnifiedRequestContext {
            request_id: CompactString::from(request_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":128,"messages":[{"role":"user","content":"hello"}]}"#,
            ),
            api_key: sample_api_key(),
            client_ip: None,
            device_id: None,
    }
}

async fn raw_response(runner: &FailoverRunner, request_id: &str) -> GatewayStreamResponse {
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        runner.execute_unified(raw_request(request_id)),
    )
    .await
    .expect("unified response must return before its bounded body channel can be drained")
    .unwrap();
    match response {
        UnifiedExecutionOutcome::Stream(response) => response,
        other => panic!("expected a raw SSE response, got {other:?}"),
    }
}

async fn assert_raw_first_frame(response: &mut GatewayStreamResponse) {
    let first = tokio::time::timeout(Duration::from_secs(2), response.body_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, MESSAGE_START, "the unknown raw marker must survive");
}

fn keepalive_request(convert: bool, stream: bool) -> UnifiedRequestContext {
    let mut request = raw_request("keepalive-regression");
    request
        .headers
        .insert("user-agent", HeaderValue::from_static("claude-cli/2.1.346"));
    if convert {
        request.endpoint_kind = InboundEndpointKind::OpenAiChatCompletions;
        request.path = "/v1/chat/completions".to_owned();
    }
    let mut body: serde_json::Value = serde_json::from_slice(&request.raw_body).unwrap();
    body["stream"] = stream.into();
    request.raw_body = Bytes::from(body.to_string());
    request
}

async fn check_stream_keepalive(convert: bool) {
    let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
    let (runner, ..) = raw_sse_runner(url, SseMode::Realtime, false);
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        runner.execute_unified(keepalive_request(convert, true)),
    )
    .await
    .expect("message_start must commit without waiting for content")
    .unwrap();
    let UnifiedExecutionOutcome::Stream(mut response) = response else {
        panic!("expected SSE: {response:?}");
    };
    if !convert {
        assert_raw_first_frame(&mut response).await;
    }
    let sender = chunks.clone();
    let drip = tokio::spawn(async move {
        while sender.send(Bytes::from_static(b"data: \n\n")).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    let expected = if convert {
        Bytes::from_static(b": keep-alive\n\n")
    } else {
        gateway_proto::build_ping_keepalive()
    };
    tokio::time::timeout(Duration::from_millis(600), async {
        for _ in 0..2 {
            let mut frame = response.body_rx.recv().await.unwrap();
            if convert && frame.starts_with(b"data: {") {
                frame = response.body_rx.recv().await.unwrap();
            }
            assert_eq!(frame, expected);
        }
    })
    .await
    .expect("empty upstream events must not starve downstream heartbeats");
    drip.abort();
    tokio::time::sleep(Duration::from_millis(65)).await;
    if convert {
        chunks.send(Bytes::from_static(b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"visible\"}}\n\n")).await.unwrap();
        let visible = tokio::time::timeout(Duration::from_millis(200), response.body_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&visible).contains("visible"));
        assert!(
            tokio::time::timeout(Duration::from_millis(80), response.body_rx.recv())
                .await
                .is_err()
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(180), response.body_rx.recv())
                .await
                .unwrap(),
            Some(expected)
        );
    } else {
        let start = Bytes::from_static(b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n");
        chunks.send(start.clone()).await.unwrap();
        assert_eq!(response.body_rx.recv().await.unwrap(), start);
        chunks
            .send(Bytes::from_static(b"event: content_block_stop\n"))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(80), response.body_rx.recv())
                .await
                .is_err()
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(180), response.body_rx.recv())
                .await
                .unwrap(),
            gateway_proto::build_claude_code_noop_delta_keepalive(3, "thinking_delta")
        );
        chunks
            .send(Bytes::from_static(
                b"data: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
            ))
            .await
            .unwrap();
        assert_eq!(
            response.body_rx.recv().await.unwrap(),
            b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":3}\n\n"[..]
        );
    }
    drop(chunks);
    server.abort();
}

#[tokio::test]
async fn raw_stream_keepalive_survives_empty_events() {
    check_stream_keepalive(false).await;
}

#[tokio::test]
async fn converted_stream_keepalive_survives_empty_events() {
    check_stream_keepalive(true).await;
}

/// The upstream connection drops after content went out. A Chat client gets one explicit error;
/// an Anthropic client gets a plain EOF, which Claude Code retries by itself. Neither may look done.
#[tokio::test]
async fn upstream_cut_after_content_never_looks_complete() {
    for (convert, cut) in [(false, true), (true, true), (true, false)] {
        let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
        let (runner, ..) = raw_sse_runner(url, SseMode::Realtime, false);
        let UnifiedExecutionOutcome::Stream(mut response) = runner
            .execute_unified(keepalive_request(convert, true))
            .await
            .unwrap()
        else {
            panic!("convert={convert}: expected SSE");
        };
        chunks.send(Bytes::from_static(b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"visible\"}}\n\n")).await.unwrap();
        let tail = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = response.body_rx.recv().await.unwrap();
                if String::from_utf8_lossy(&frame).contains("visible") {
                    break;
                }
            }
            if cut {
                // Closes the socket inside the chunked body: a transport error, not a clean EOF.
                server.abort();
            } else {
                chunks.send(Bytes::from_static(b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n")).await.unwrap();
                chunks.send(Bytes::from_static(MESSAGE_END)).await.unwrap();
                drop(chunks);
            }
            collect_rx_bytes(response.body_rx).await
        })
        .await
        .unwrap();
        let tail = String::from_utf8(tail).unwrap();
        let errors = tail.matches("\"error\"").count();
        if !convert {
            assert_eq!(errors, 0, "{tail}");
            assert!(!tail.contains("message_stop"), "{tail}");
        } else if cut {
            assert_eq!(tail.matches("data: {\"error\":").count(), 1, "{tail}");
            assert!(tail.contains("\"code\":\"server_error\""), "{tail}");
            assert!(!tail.contains("[DONE]"), "{tail}");
            assert!(!tail.contains("\"finish_reason\":\"stop\""), "{tail}");
        } else {
            assert_eq!(errors, 0, "{tail}");
            assert_eq!(tail.matches("data: [DONE]").count(), 1, "{tail}");
        }
    }
}

#[tokio::test]
async fn non_stream_keepalive_collection_outlives_silent_cap() {
    for convert in [false, true] {
        let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
        let (runner, ..) = raw_sse_runner(url, SseMode::Realtime, false);
        let request = keepalive_request(convert, false);
        let started = std::time::Instant::now() - Duration::from_millis(54_700);
        let result = runner.execute_unified_with_deadline(
            request,
            Some(started),
            Some(started + Duration::from_secs(55)),
            None,
        );
        let finish = async move {
            tokio::time::sleep(Duration::from_millis(450)).await;
            let _ = chunks.send(Bytes::from_static(MESSAGE_END)).await;
        };
        let (outcome, ()) = tokio::join!(result, finish);
        let UnifiedExecutionOutcome::Immediate(response) = outcome.unwrap() else {
            panic!("expected full response");
        };
        assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
        server.abort();
    }
}

#[tokio::test]
async fn raw_sse_malformed_first_frame_is_upstream_502() {
    let (url, chunks, server) =
        gated_endpoint(Bytes::from_static(b"event: message_start\ndata: {bad\n\n")).await;
    drop(chunks);
    let (runner, engine, auth, logs) = raw_sse_runner(url, SseMode::Realtime, false);
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        runner.execute_unified(raw_request("raw-malformed-first-frame")),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(error, GatewayError::Upstream(_)));
    assert_eq!(error.http_status(), 502);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(engine.node_health_snapshot("api_endpoint:ep1").3, 1);
    assert!(logs.usage.lock().unwrap().is_empty());
    assert!(auth.deltas.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn converted_stream_logs_content_and_timeout_seen_only_at_eof() {
    // 最后一帧故意不发空行，只有 EOF 才会解码。不开翻译也必须记录原事件。
    for timeout in [false, true] {
        let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
        let (runner, _engine, _auth, logs) = raw_sse_runner(url, SseMode::Realtime, false);
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_unified(keepalive_request(true, true)),
        )
        .await
        .unwrap()
        .unwrap();
        let UnifiedExecutionOutcome::Stream(response) = response else {
            panic!("expected converted SSE");
        };
        // 拉开首字节和首个正文事件的时间，避免首字节兜底值也能通过。
        tokio::time::sleep(Duration::from_millis(20)).await;
        let tail = if timeout {
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"stream_timeout\",\"message\":\"timeout\"}}"
        } else {
            concat!(
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"tail-only\"}}"
            )
        };
        chunks
            .send(Bytes::from_static(tail.as_bytes()))
            .await
            .unwrap();
        drop(chunks);
        let body = tokio::time::timeout(Duration::from_secs(2), collect_rx_bytes(response.body_rx))
            .await
            .unwrap();
        let rows = logs.usage.lock().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        if timeout {
            assert_eq!(row.error_code.as_deref(), Some("stream_timeout"));
        } else {
            assert!(String::from_utf8_lossy(&body).contains("tail-only"));
            assert!(row.first_token_ms.unwrap() > row.first_byte_ms.unwrap());
        }
        server.abort();
    }
}

#[tokio::test]
async fn raw_sse_finish_disconnect_logs_cancelled_and_bills_only_observed_usage() {
    let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
    let (runner, engine, auth, logs) = raw_sse_runner(url, SseMode::Realtime, false);
    let mut response = raw_response(&runner, "raw-finish-disconnect").await;
    assert_raw_first_frame(&mut response).await;
    drop(response.body_rx);

    // No blank delimiter: push_chunk buffers this valid frame; only finish tries to send it.
    chunks
        .send(Bytes::from_static(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}",
        ))
        .await
        .unwrap();
    drop(chunks);
    wait_until_zero_leases(&engine, 2000).await;
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(engine.node_health_snapshot("api_endpoint:ep1").3, 0);
    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status, Some(499));
    assert_eq!(usage[0].final_state.as_deref(), Some("cancelled"));
    assert_eq!(usage[0].error_code.as_deref(), Some("client_cancelled"));
    let attempts = logs.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert_eq!(attempt.request_id, usage[0].request_id);
    assert_eq!(attempt.attempt_no, 1);
    assert_eq!(attempt.terminal_state.as_deref(), Some("cancelled"));
    assert_eq!(attempt.error_code.as_deref(), Some("client_cancelled"));
    assert_eq!(attempt.downstream_committed, Some(1));
    assert_eq!(attempt.upstream_status, Some(200));
    assert_eq!(attempt.ttft_ms, usage[0].first_byte_ms);
    assert!(attempt.usage_json.is_none());
    // #4497: a client disconnect is logged as cancelled (never success) and bills only the
    // usage the upstream already reported (message_start input_tokens=100); nothing is invented.
    assert_eq!(usage[0].input_tokens, 100);
    assert_eq!(usage[0].output_tokens, 0);
    let deltas = auth.deltas.lock().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].tokens_in, 100);
    assert_eq!(deltas[0].tokens_out, 0);
    server.abort();
}

#[tokio::test]
async fn raw_sse_finish_malformed_tail_penalizes_upstream_and_logs_incomplete() {
    let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
    let (runner, engine, auth, logs) = raw_sse_runner(url, SseMode::Realtime, false);
    let mut response = raw_response(&runner, "raw-finish-malformed").await;
    assert_raw_first_frame(&mut response).await;
    chunks
        .send(Bytes::from_static(b"event: message_delta\ndata: {bad"))
        .await
        .unwrap();
    drop(chunks);
    tokio::time::timeout(Duration::from_secs(2), collect_rx_bytes(response.body_rx))
        .await
        .unwrap();

    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(engine.node_health_snapshot("api_endpoint:ep1").3, 1);
    // #4497: a malformed tail is an incomplete stream (never verified success); only the usage
    // the upstream already reported is retained and billed.
    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].final_state.as_deref(), Some("incomplete"));
    assert_eq!(
        usage[0].error_code.as_deref(),
        Some("upstream_stream_error")
    );
    assert_eq!(usage[0].input_tokens, 100);
    assert_eq!(usage[0].output_tokens, 0);
    let deltas = auth.deltas.lock().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].tokens_in, 100);
    assert_eq!(deltas[0].tokens_out, 0);
    server.abort();
}

const POLICY_MESSAGE: &str = "API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy (https://www.anthropic.com/legal/aup).";

fn sse_error_frame(status: u16, message: &str, with_type: bool) -> Bytes {
    let mut error =
        serde_json::json!({"status":status, "code":"upstream_invalid_request", "message":message});
    if with_type {
        error["type"] = "invalid_request_error".into();
    }
    Bytes::from(format!(
        "event: error\ndata: {{\"type\":\"error\",\"error\":{error}}}\n\n"
    ))
}

#[derive(Default)]
struct SseRiskGate {
    bans: Mutex<Vec<u16>>,
    replay: Mutex<Vec<u16>>,
    device_trusted: Mutex<Vec<bool>>,
}

#[async_trait]
impl PreDispatchGate for SseRiskGate {
    async fn evaluate(&self, _: &PreDispatchInput<'_>) -> Result<PreDispatchDecision, RiskError> {
        Ok(PreDispatchDecision::Allow)
    }

    fn remember_upstream_400_replay(
        &self,
        _: Option<&str>,
        _: &str,
        _: &str,
        body: &[u8],
        status: u16,
        _: Option<&str>,
        _: &str,
        _: Option<&str>,
        _: &str,
    ) {
        assert!(!body.is_empty());
        self.replay.lock().unwrap().push(status);
    }

    async fn record_upstream_400_refusal_or_session_ban(
        &self,
        _: &gateway_store::RiskPrincipal,
        _: &str,
        status: u16,
        _: Option<&str>,
        message: &str,
        _: Option<&str>,
    ) -> Result<Option<gateway_store::BanRecord>, RiskError> {
        self.bans.lock().unwrap().push(status);
        Ok(Some(gateway_store::BanRecord {
            scope: "session".into(),
            key: "sess-re".into(),
            reason: gateway_risk::classify_upstream_400_error(status, None, message, None)
                .unwrap()
                .reason,
            http_status: status,
            expires_at_ms: None,
        }))
    }

    async fn remember_upstream_refusal_body(
        &self,
        input: &gateway_risk::UpstreamRefusalRememberInput<'_>,
    ) -> Result<Option<String>, RiskError> {
        assert_eq!(input.http_status, 400);
        self.device_trusted
            .lock()
            .unwrap()
            .push(input.device_trusted);
        Ok(None)
    }
}

#[tokio::test]
async fn sse_guard_before_commit_and_during_non_stream_collection() {
    for (convert, stream, message) in [
        (false, true, POLICY_MESSAGE),
        (true, true, POLICY_MESSAGE),
        (false, false, POLICY_MESSAGE),
        (true, false, POLICY_MESSAGE),
        (
            false,
            true,
            "Claude Code is only authorized for official clients",
        ),
    ] {
        let policy = message == POLICY_MESSAGE;
        let (url, chunks, server) = gated_endpoint(sse_error_frame(400, message, false)).await;
        drop(chunks);
        let gate = Arc::new(SseRiskGate::default());
        let (runner, _, _, logs) =
            raw_sse_runner_with_gate(url, SseMode::Realtime, false, gate.clone());
        let outcome = runner
            .execute_unified(keepalive_request(convert, stream))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(
            resp.status,
            StatusCode::BAD_REQUEST,
            "{convert} {stream} {:?}",
            resp.body
        );
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        let expected_code = if policy {
            "refusal_guard"
        } else {
            "client_protocol_400_guard"
        };
        assert_eq!(body["error"]["code"], expected_code, "{body}");
        assert_ne!(body["error"]["message"], message);
        assert_eq!(*gate.bans.lock().unwrap(), [400]);
        assert_eq!(*gate.replay.lock().unwrap(), [400]);
        assert_eq!(
            gate.device_trusted.lock().unwrap().len(),
            usize::from(policy)
        );
        let usage = logs.usage.lock().unwrap();
        assert_eq!(usage[0].upstream_400_message.as_deref(), Some(message));
        let details: serde_json::Value =
            serde_json::from_str(usage[0].error_details.as_deref().unwrap()).unwrap();
        assert_eq!(details["is_policy_refusal"], policy);
        server.abort();
    }
}

#[tokio::test]
async fn sse_guard_after_commit_respects_reasoning_extraction_device_threshold() {
    for convert in [false, true] {
        for message in [
            POLICY_MESSAGE,
            "reverse engineering or duplicating model outputs is prohibited",
        ] {
            let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
            let gate = Arc::new(SseRiskGate::default());
            let (runner, _, _, logs) =
                raw_sse_runner_with_gate(url, SseMode::Realtime, false, gate.clone());
            let UnifiedExecutionOutcome::Stream(response) = runner
                .execute_unified(keepalive_request(convert, true))
                .await
                .unwrap()
            else {
                panic!("expected stream")
            };
            chunks
                .send(sse_error_frame(400, message, true))
                .await
                .unwrap();
            drop(chunks);
            let body =
                tokio::time::timeout(Duration::from_secs(2), collect_rx_bytes(response.body_rx))
                    .await
                    .unwrap();
            assert_eq!(*gate.bans.lock().unwrap(), [400]);
            assert_eq!(*gate.replay.lock().unwrap(), [400]);
            // A session-only record must not bypass the distinct-session threshold.
            assert_eq!(
                *gate.device_trusted.lock().unwrap(),
                [message == POLICY_MESSAGE]
            );
            let body = String::from_utf8_lossy(&body);
            assert!(
                body.contains("refusal_guard") && !body.contains(message),
                "{body}"
            );
            let usage = logs.usage.lock().unwrap();
            assert_eq!(usage[0].error_message.as_deref(), Some(message));
            let details: serde_json::Value =
                serde_json::from_str(usage[0].error_details.as_deref().unwrap()).unwrap();
            assert_eq!(details["ban_scope"], "session");
            assert_eq!(details["upstream_status"], 400);
            server.abort();
        }
    }
}

#[tokio::test]
async fn sse_guard_ignores_stop_reason_non_400_and_exempt_errors() {
    for convert in [false, true] {
        for tail in [
            Bytes::from(String::from_utf8_lossy(MESSAGE_END).replace("end_turn", "refusal")),
            sse_error_frame(403, POLICY_MESSAGE, true),
            sse_error_frame(422, POLICY_MESSAGE, true),
            sse_error_frame(400, "prompt is too long", true),
            Bytes::from_static(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"status\":400,\"retryable\":true,\"type\":\"invalid_request_error\",\"message\":\"Usage Policy\"}}\n\n"),
        ] {
            let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
            let gate = Arc::new(SseRiskGate::default());
            let (runner, ..) =
                raw_sse_runner_with_gate(url, SseMode::Realtime, false, gate.clone());
            let UnifiedExecutionOutcome::Stream(response) = runner
                .execute_unified(keepalive_request(convert, true))
                .await
                .unwrap()
            else {
                panic!("expected stream")
            };
            chunks.send(tail).await.unwrap();
            drop(chunks);
            tokio::time::timeout(Duration::from_secs(2), collect_rx_bytes(response.body_rx))
                .await
                .unwrap();
            assert!(gate.bans.lock().unwrap().is_empty());
            assert!(gate.replay.lock().unwrap().is_empty());
            assert!(gate.device_trusted.lock().unwrap().is_empty());
            server.abort();
        }
    }
}

#[tokio::test]
async fn raw_sse_verified_failed_completion_sends_error_without_success_or_billing() {
    for (upstream_error, native_handoff) in [(false, false), (true, false), (true, true)] {
        let mut first_chunk = MESSAGE_START.to_vec();
        if upstream_error {
            first_chunk.extend_from_slice(
                b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"upstream failed\"}}\n\n",
            );
        }
        if native_handoff {
            // Validation can accept the terminal metadata even though a public error
            // caused the Verified processor to discard all buffered output.
            first_chunk.extend_from_slice(MESSAGE_END);
            first_chunk.extend_from_slice(
                b"event: kin_provider_result\ndata: {\"type\":\"kin_provider_result\",\"schema_version\":2,\"provider_complete\":true,\"usage_complete\":true,\"http_status\":200,\"message_id\":\"msg_raw\",\"model\":\"claude-sonnet-4-6\",\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":100,\"output_tokens\":2}}\n\n",
            );
        }
        let (url, chunks, server) = gated_endpoint(Bytes::from(first_chunk)).await;
        drop(chunks);
        let (runner, engine, auth, logs) = raw_sse_runner(url, SseMode::Verified, native_handoff);
        let response = raw_response(&runner, "raw-unverified-eof").await;
        let body = tokio::time::timeout(Duration::from_secs(2), collect_rx_bytes(response.body_rx))
            .await
            .unwrap();
        let body = String::from_utf8(body).unwrap();
        assert_eq!(body.matches("event: error\n").count(), 1);
        assert!(
            !body.contains("message_start"),
            "unverified data must remain buffered"
        );
        assert!(
            !body.contains("message_stop"),
            "a failed stream must not claim completion"
        );
        assert!(!body.contains("kin_provider_result"));
        let payload: serde_json::Value = serde_json::from_str(
            body.lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(payload["type"], "error");
        assert_eq!(payload["error"]["type"], "api_error");
        assert!(
            payload["error"]["message"]
                .as_str()
                .unwrap()
                .contains("verified")
        );
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(engine.node_health_snapshot("api_endpoint:ep1").3, 1);
        assert!(logs.usage.lock().unwrap().is_empty());
        assert!(auth.deltas.lock().unwrap().is_empty());
        server.abort();
    }
}

#[tokio::test]
async fn raw_sse_verified_missing_terminal_with_closed_receiver_is_aborted() {
    let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
    drop(chunks);
    let (runner, engine, auth, logs) = raw_sse_runner(url, SseMode::Verified, false);
    let response = raw_response(&runner, "raw-unverified-disconnect").await;
    drop(response.body_rx);
    wait_until_zero_leases(&engine, 2000).await;
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(engine.node_health_snapshot("api_endpoint:ep1").3, 0);
    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status, Some(499));
    assert_eq!(usage[0].final_state.as_deref(), Some("cancelled"));
    assert_eq!(usage[0].error_code.as_deref(), Some("client_cancelled"));
    let attempts = logs.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert_eq!(attempt.request_id, usage[0].request_id);
    assert_eq!(attempt.attempt_no, 1);
    assert_eq!(attempt.terminal_state.as_deref(), Some("cancelled"));
    assert_eq!(attempt.error_code.as_deref(), Some("client_cancelled"));
    assert_eq!(attempt.downstream_committed, Some(1));
    assert_eq!(attempt.upstream_status, Some(200));
    assert_eq!(attempt.ttft_ms, usage[0].first_byte_ms);
    assert!(attempt.usage_json.is_none());
    assert!(auth.deltas.lock().unwrap().is_empty());
    server.abort();
}

async fn capture_native_request(
    ctx: UnifiedRequestContext,
    policy: Option<serde_json::Value>,
    preserve_signatures: bool,
) -> (HeaderMap, Bytes) {
    let (headers, body, _) =
        capture_native_exchange(ctx, policy, preserve_signatures, MESSAGE_START).await;
    (headers, body)
}

async fn capture_native_exchange(
    ctx: UnifiedRequestContext,
    policy: Option<serde_json::Value>,
    preserve_signatures: bool,
    start: &'static [u8],
) -> (HeaderMap, Bytes, Arc<MockLogSink>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut captured) = mpsc::channel(1);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let service = service_fn(move |request: Request<Incoming>| {
            let tx = tx.clone();
            async move {
                let (parts, body) = request.into_parts();
                tx.send((parts.headers, body.collect().await.unwrap().to_bytes()))
                    .await
                    .unwrap();
                Ok::<_, Infallible>(
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(http_body_util::Full::new(Bytes::from(
                            [start, MESSAGE_END].concat(),
                        )))
                        .unwrap(),
                )
            }
        });
        let _ = hyper_http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });
    let (runner, engine, _, logs) = endpoint_runner(
        url,
        SseMode::Realtime,
        false,
        Arc::new(NoopPreDispatchGate),
        policy,
        preserve_signatures,
    );
    let UnifiedExecutionOutcome::Stream(response) = runner.execute_unified(ctx).await.unwrap()
    else {
        panic!("expected native stream");
    };
    collect_rx_bytes(response.body_rx).await;
    wait_until_zero_leases(&engine, 1000).await;
    let (headers, body) = captured.recv().await.unwrap();
    server.abort();
    (headers, body, logs)
}

async fn assert_unsplit_cache_write(
    caller: bool,
    requested: Option<&str>,
    header: Option<&'static str>,
    expected: Option<&str>,
) {
    use serde_json::{Value, json};
    let mut ctx = raw_request("cache-write");
    let mut body: Value = serde_json::from_slice(&ctx.raw_body).unwrap();
    body["cache_control"] = json!({"type": "ephemeral"});
    if let Some(ttl) = requested {
        body["cache_control"]["ttl"] = json!(ttl);
    }
    if let Some(ttl) = header {
        ctx.headers
            .insert("x-kin-cache-ttl", HeaderValue::from_static(ttl));
    }
    let original = Bytes::from(serde_json::to_vec(&body).unwrap());
    ctx.raw_body = original.clone();
    let (_, sent, logs) = capture_native_exchange(
        ctx, caller.then(|| json!("caller")), false,
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_cache\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":1000}}}\n\n",
    ).await;
    if caller {
        assert_eq!(sent, original);
    }
    let actual: Value = serde_json::from_slice(&sent).unwrap();
    assert_eq!(actual["cache_control"]["type"], "ephemeral");
    assert_eq!(actual["cache_control"]["ttl"].as_str(), expected);
    let rows = logs.usage.lock().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    let (short, long, cost) = if expected == Some("1h") {
        (0, 1000, 0.006)
    } else {
        (1000, 0, 0.00375)
    };
    assert_eq!(
        (row.cache_creation_5m_tokens, row.cache_creation_1h_tokens),
        (short, long)
    );
    assert!((row.cache_creation_cost.unwrap() - cost).abs() < 1e-12);
}

#[tokio::test]
async fn unsplit_cache_write_prices_filled_ttl() {
    assert_unsplit_cache_write(false, None, None, Some("1h")).await;
}

#[tokio::test]
async fn unsplit_cache_write_prices_capped_ttl() {
    assert_unsplit_cache_write(false, Some("1h"), Some("5m"), Some("5m")).await;
}

#[tokio::test]
async fn unsplit_cache_write_prices_preserved_breakpoint_without_ttl() {
    assert_unsplit_cache_write(true, None, Some("1h"), None).await;
    assert_unsplit_cache_write(true, None, None, None).await;
}

#[tokio::test]
async fn claude_native_fidelity_request() {
    let mut ctx = raw_request("native-request");
    let original = Bytes::from_static(
        br#"{ "stream":true, "model":"claude-sonnet-4-6", "max_tokens":128,
          "messages":[{"role":"user","content":[{"type":"text","text":"a\u003cb","cache_control":{"type":"ephemeral"}}]}],
          "future_field":{"number":9007199254740993} }"#,
    );
    ctx.raw_body = original.clone();
    for (name, value) in [
        ("user-agent", "synthetic-client/1"),
        ("x-app", "cli"),
        ("x-stainless-lang", "js"),
        (
            "x-claude-code-session-id",
            "11111111-1111-4111-8111-111111111111",
        ),
        ("x-api-key", "caller-only"),
        ("authorization", "Bearer caller-only"),
        ("cookie", "private=test"),
        ("x-forwarded-for", "private"),
        ("connection", "x-stainless-os"),
        ("x-stainless-os", "private"),
    ] {
        ctx.headers.insert(name, HeaderValue::from_static(value));
    }
    let (headers, sent) =
        capture_native_request(ctx, Some(serde_json::json!("caller")), false).await;
    assert_eq!(sent, original);
    assert_eq!(headers["user-agent"], "synthetic-client/1");
    assert_eq!(headers["x-app"], "cli");
    assert_eq!(headers["x-stainless-lang"], "js");
    assert_eq!(
        headers["x-claude-code-session-id"],
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(headers["x-api-key"], "sk-test");
    for name in [
        "authorization",
        "cookie",
        "x-forwarded-for",
        "x-stainless-os",
    ] {
        assert!(!headers.contains_key(name), "{name}");
    }
}

#[tokio::test]
async fn claude_native_fidelity_tool_empty_properties() {
    for (caller, schema, preserve) in [
        (true, r#"{"type":"object"}"#, true),
        (false, r#"{"type":"object"}"#, false),
        (true, r#"{}"#, false),
    ] {
        let mut ctx = raw_request("native-tool-schema");
        let original = Bytes::from(format!(
            r#"{{ "model":"claude-sonnet-4-6", "stream":true, "max_tokens":512,
            "tools":[{{"name":"inspect","input_schema":{schema}}},{{"name":"other","input_schema":{{"type":"object","properties":{{}}}}}}],
            "messages":[{{"role":"user","content":"inspect"}}], "future":123 }}"#
        ));
        ctx.raw_body = original.clone();
        let policy = caller.then(|| serde_json::json!("caller"));
        let (_, sent) = capture_native_request(ctx, policy, false).await;
        if preserve {
            assert_eq!(sent, original);
        } else {
            let body: serde_json::Value = serde_json::from_slice(&sent).unwrap();
            assert_eq!(
                body["tools"][0]["input_schema"],
                serde_json::json!({"type":"object","properties":{}})
            );
            assert!(body.get("future").is_none());
        }
    }
}

#[tokio::test]
async fn claude_native_fidelity_signed_tool_history() {
    let original = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":4096,
        "messages":[
          {"role":"user","content":"inspect"},
          {"role":"assistant","content":[
            {"type":"thinking","thinking":"test","signature":"opaque\u002bsignature=="},
            {"type":"redacted_thinking","data":"opaque\/ciphertext=="},
            {"type":"tool_use","id":"toolu_native_1","name":"inspect","input":{"n":9007199254740993}}]},
          {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_native_1","is_error":true,"content":"failed"}]}
        ]}"#,
    );
    for preserve in [true, false] {
        let mut ctx = raw_request("native-history");
        ctx.raw_body = original.clone();
        let (_, sent) =
            capture_native_request(ctx, Some(serde_json::json!("caller")), preserve).await;
        if preserve {
            assert_eq!(sent, original);
        } else {
            let sent = std::str::from_utf8(&sent).unwrap();
            assert!(!sent.contains("signature"));
            assert!(!sent.contains("ciphertext"));
            assert!(sent.contains("toolu_native_1"));
        }
    }
}

#[tokio::test]
async fn claude_native_fidelity_policy_fallback() {
    for policy in [None, Some(serde_json::json!({"mode":"caller"}))] {
        let mut ctx = raw_request("native-fallback");
        ctx.raw_body = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","max_tokens":128,"stream":true,"messages":[{"role":"user","content":"test"}],"extension":{"private":true},"metadata":{"_kinAccountId":"private"}}"#,
        );
        ctx.headers.insert("x-app", HeaderValue::from_static("cli"));
        let caller = policy.is_some();
        let (headers, sent) = capture_native_request(ctx, policy, false).await;
        let body: serde_json::Value = serde_json::from_slice(&sent).unwrap();
        assert!(body.get("extension").is_none());
        assert!(body["metadata"].get("_kinAccountId").is_none());
        assert_eq!(headers.contains_key("x-app"), caller);
        assert!(!headers.contains_key("x-claude-code-session-id"));
    }
}

#[tokio::test]
async fn claude_native_fidelity_public_frames_only() {
    let mut prelude = Vec::new();
    for _ in 0..8 {
        prelude.extend_from_slice(b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
    }
    let mut upstream = prelude.clone();
    upstream.extend_from_slice(b"event: kin_outbound_headers\n\n");
    upstream.extend_from_slice(
        b"event: response_headers\ndata: {\"type\":\"response_headers\",\"headers\":{}}\n\n",
    );
    upstream.extend_from_slice(MESSAGE_START);
    let (url, chunks, server) = gated_endpoint(Bytes::from(upstream)).await;
    let (runner, ..) = endpoint_runner(
        url,
        SseMode::Realtime,
        false,
        Arc::new(NoopPreDispatchGate),
        Some(serde_json::json!("caller")),
        false,
    );
    let response = raw_response(&runner, "native-fields").await;
    // The fixture injects heartbeats every 120 ms on ordinary streams.
    tokio::time::sleep(Duration::from_millis(300)).await;
    chunks.send(Bytes::from_static(MESSAGE_END)).await.unwrap();
    drop(chunks);
    let body = collect_rx_bytes(response.body_rx).await;
    server.abort();
    assert_eq!(
        body,
        [prelude.as_slice(), MESSAGE_START, MESSAGE_END].concat()
    );
}

#[tokio::test]
async fn claude_native_boundary_invalid_data_then_usage() {
    let middle = b"data: {invalid]\r\n\r\n: still live\r\n\r\n";
    assert_caller_entity([MESSAGE_START, middle, MESSAGE_END].concat(), None).await;
}

#[tokio::test]
async fn claude_native_boundary_recorded_unknown_events() {
    assert_caller_entity(
        [
            MESSAGE_START,
            b"event: broken\ndata: {invalid]\n\n",
            MESSAGE_END,
            b"event: tail\r\ndata: unfinished",
        ]
        .concat(),
        None,
    )
    .await;
}

#[tokio::test]
async fn claude_native_boundary_transport_cut_keeps_public_prefix_incomplete() {
    let fragment = b"data: {\"type\":\"content_block_";
    // Keep the chunked response open until the client sees the committed frame.
    let (url, _chunks, server) =
        gated_endpoint(Bytes::from([MESSAGE_START, fragment].concat())).await;
    let (runner, engine, auth, logs) = endpoint_runner(
        url,
        SseMode::Realtime,
        false,
        Arc::new(NoopPreDispatchGate),
        Some(serde_json::json!("caller")),
        false,
    );
    let mut response = raw_response(&runner, "native-transport-cut").await;
    assert_raw_first_frame(&mut response).await;
    server.abort();
    let tail = tokio::time::timeout(Duration::from_secs(3), collect_rx_bytes(response.body_rx))
        .await
        .unwrap();
    assert_eq!(tail.as_slice(), fragment);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(
        logs.usage.lock().unwrap()[0].final_state.as_deref(),
        Some("incomplete")
    );
    let deltas = auth.deltas.lock().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!((deltas[0].tokens_in, deltas[0].tokens_out), (100, 0));
}

#[tokio::test]
async fn claude_native_boundary_incomplete_remains_incomplete() {
    let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
    let (runner, engine, auth, logs) = endpoint_runner(
        url,
        SseMode::Realtime,
        false,
        Arc::new(NoopPreDispatchGate),
        Some(serde_json::json!("caller")),
        false,
    );
    let mut response = raw_response(&runner, "native-cut").await;
    assert_raw_first_frame(&mut response).await;
    let fragment = Bytes::from_static(b"data: {invalid]");
    chunks.send(fragment.clone()).await.unwrap();
    drop(chunks);
    let tail = tokio::time::timeout(Duration::from_secs(3), collect_rx_bytes(response.body_rx))
        .await
        .unwrap();
    server.abort();
    assert_eq!(tail.as_slice(), fragment.as_ref());
    assert_eq!(engine.health().active_leases, 0);
    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage[0].final_state.as_deref(), Some("incomplete"));
    let deltas = auth.deltas.lock().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!((deltas[0].tokens_in, deltas[0].tokens_out), (100, 0));
}

#[tokio::test]
async fn claude_native_boundary_trailing_data_fragment() {
    assert_caller_entity(
        [MESSAGE_START, MESSAGE_END, b"data: {\"partial\":"].concat(),
        None,
    )
    .await;
}

#[tokio::test]
async fn claude_native_boundary_gzip() {
    use base64::Engine as _;
    // gzip.compress(MESSAGE_START + MESSAGE_END, mtime=0), split inside the gzip header.
    let encoded = base64::engine::general_purpose::STANDARD
        .decode("H4sIAAAAAAAC/3WQwWrDMAyG73mKonMM6Sg9+FXGMKIWITS1giS3lJJ3n9yx0m70ZKTffPokOlOxuDmRKo6U1FCsy2gYNzew60IQ4SWE/reGeIMpt1zHJHhpCWeavXOYsWYKyqWQhV3YeyY8NxiqTg4qDXTgYj4e4udXD/XBLEu1ZHykohC3w9ADV3vuDevqPLykE8qRxKleBFUKQqO43cQF1q6j1+XczfDdcvfQnX5e11DjJQmhL+HfqORkVRz7ZPpH62P9P7NR3t+Tl6b5DZeA5k+EAQAA")
        .unwrap();
    assert_caller_entity([MESSAGE_START, MESSAGE_END].concat(), Some(encoded)).await;
}

#[tokio::test]
async fn claude_native_boundary_large_public_line() {
    let mut expected = MESSAGE_START.to_vec();
    expected.extend_from_slice(b"event: future\r\ndata: {\"type\":\"future\",\"opaque\":\"");
    expected.resize(expected.len() + 17 * 1024 * 1024, b'x');
    expected.extend_from_slice(b"\"}\r\n\r\n");
    expected.extend_from_slice(MESSAGE_END);
    assert_caller_entity(expected, None).await;
}

async fn assert_caller_entity(expected: Vec<u8>, gzip: Option<Vec<u8>>) {
    let compressed = gzip.is_some();
    let split = if compressed { 7 } else { MESSAGE_START.len() };
    let wire = gzip.as_deref().unwrap_or(&expected);
    let (url, chunks, server) =
        gated_encoded_endpoint(Bytes::copy_from_slice(&wire[..split]), compressed).await;
    let (runner, engine, auth, logs) = endpoint_runner(
        url,
        SseMode::Realtime,
        false,
        Arc::new(NoopPreDispatchGate),
        Some(serde_json::json!("caller")),
        false,
    );
    if compressed {
        chunks
            .send(Bytes::copy_from_slice(&wire[split..]))
            .await
            .unwrap();
    }
    let response = if compressed {
        drop(chunks);
        raw_response(&runner, "native-gzip").await
    } else {
        let mut response = raw_response(&runner, "native-after-start").await;
        assert_raw_first_frame(&mut response).await;
        chunks
            .send(Bytes::copy_from_slice(&wire[split..]))
            .await
            .unwrap();
        drop(chunks);
        response
    };
    assert!(!response.headers.contains_key("content-encoding"));
    assert!(!response.headers.contains_key("content-length"));
    let body = tokio::time::timeout(Duration::from_secs(30), collect_rx_bytes(response.body_rx))
        .await
        .expect("caller stream stalled");
    server.abort();
    let expected = if compressed {
        &expected[..]
    } else {
        &expected[split..]
    };
    // Do not print a 17 MiB assertion diff on failure.
    assert_eq!(body.len(), expected.len(), "bytes after the initial read");
    assert!(
        body == expected,
        "first differing byte {:?}",
        body.iter().zip(expected).position(|(a, b)| a != b)
    );
    assert_eq!(engine.health().active_leases, 0);
    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status, Some(200));
    let deltas = auth.deltas.lock().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!((deltas[0].tokens_in, deltas[0].tokens_out), (100, 2));
}

#[tokio::test]
async fn claude_native_boundary_preserves_error_guard_and_internal_filter() {
    let (url, chunks, server) = gated_endpoint(Bytes::from_static(MESSAGE_START)).await;
    let gate = Arc::new(SseRiskGate::default());
    let (runner, _, _, _) = endpoint_runner(
        url,
        SseMode::Realtime,
        false,
        gate.clone(),
        Some(serde_json::json!("caller")),
        false,
    );
    let mut response = raw_response(&runner, "native-error-guard").await;
    assert_raw_first_frame(&mut response).await;
    let mut tail = b"data: {invalid]\n\nevent: kin_outbound_headers\ndata: {\"type\":\"kin_outbound_headers\",\"private\":\"internal-only\"}\n\n".to_vec();
    tail.extend_from_slice(&sse_error_frame(400, POLICY_MESSAGE, true));
    chunks.send(Bytes::from(tail)).await.unwrap();
    drop(chunks);
    let body = tokio::time::timeout(Duration::from_secs(3), collect_rx_bytes(response.body_rx))
        .await
        .unwrap();
    server.abort();
    let body = String::from_utf8(body).unwrap();
    assert!(body.starts_with("data: {invalid]\n\n"));
    assert!(!body.contains("internal-only") && !body.contains(POLICY_MESSAGE));
    assert!(body.contains("refusal_guard"));
    assert_eq!(*gate.bans.lock().unwrap(), [400]);
    assert_eq!(*gate.replay.lock().unwrap(), [400]);
}

#[tokio::test]
async fn claude_native_fidelity_sse() {
    for mode in [SseMode::Realtime, SseMode::Verified] {
        let expected = [
            b": prelude\r\n\r\nid: 42\r\nretry: 1200\r\n\r\n".as_slice(),
            MESSAGE_START,
            b": between\r\n\r\nevent: future\r\ndata: {\"type\":\r\ndata: \"future\"}\r\n\r\n",
            MESSAGE_END,
            b": trailing fragment",
        ]
        .concat();
        let (url, chunks, server) = gated_endpoint(Bytes::from(expected.clone())).await;
        drop(chunks);
        let (runner, engine, auth, _) = endpoint_runner(
            url,
            mode,
            false,
            Arc::new(NoopPreDispatchGate),
            Some(serde_json::json!("caller")),
            false,
        );
        let response = raw_response(&runner, "native-response").await;
        let body = collect_rx_bytes(response.body_rx).await;
        server.abort();
        assert_eq!(body, expected, "{mode:?}");
        assert_eq!(engine.health().active_leases, 0);
        let deltas = auth.deltas.lock().unwrap();
        assert_eq!(deltas.len(), 1);
        assert_eq!((deltas[0].tokens_in, deltas[0].tokens_out), (100, 2));
    }
}

#[tokio::test]
async fn raw_sse_first_chunk_larger_than_channel_returns_and_preserves_all_bytes() {
    for mode in [SseMode::Realtime, SseMode::Verified] {
        for crlf in [false, true] {
            let mut first_chunk = MESSAGE_START.to_vec();
            for _ in 0..32 {
                first_chunk.extend_from_slice(b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
            }
            first_chunk.extend_from_slice(MESSAGE_END);
            if crlf {
                first_chunk = String::from_utf8(first_chunk)
                    .unwrap()
                    .replace('\n', "\r\n")
                    .into_bytes();
            }
            let expected = first_chunk.clone();
            let (url, chunks, server) = gated_endpoint(Bytes::from(first_chunk)).await;
            drop(chunks);
            let (runner, engine, auth, logs) = raw_sse_runner(url, mode, false);
            let response = raw_response(&runner, "raw-many-first-frames").await;
            let body =
                tokio::time::timeout(Duration::from_secs(2), collect_rx_bytes(response.body_rx))
                    .await
                    .unwrap();
            assert_eq!(body, expected, "mode {mode:?}, CRLF {crlf}");
            assert_eq!(engine.health().active_leases, 0);
            assert_eq!(engine.node_health_snapshot("api_endpoint:ep1").3, 0);
            let usage = logs.usage.lock().unwrap();
            assert_eq!(usage.len(), 1);
            assert_eq!(usage[0].status, Some(200));
            let deltas = auth.deltas.lock().unwrap();
            assert_eq!(deltas.len(), 1);
            assert_eq!((deltas[0].tokens_in, deltas[0].tokens_out), (100, 2));
            server.abort();
        }
    }
}

#[tokio::test]
async fn raw_sse_many_non_ping_pre_commit_frames_no_channel_deadlock() {
    let mut payload = Vec::new();
    for idx in 0..16 {
        payload.extend_from_slice(
            format!("event: custom_init\ndata: {{\"type\":\"custom_init\",\"idx\":{idx}}}\n\n")
                .as_bytes(),
        );
    }
    payload.extend_from_slice(MESSAGE_START);
    payload.extend_from_slice(MESSAGE_END);
    let expected = payload.clone();

    let (url, chunks, server) = gated_endpoint(Bytes::from(payload)).await;
    drop(chunks);
    let (runner, engine, _auth, logs) = raw_sse_runner(url, SseMode::Realtime, false);
    let response = tokio::time::timeout(Duration::from_secs(2), async {
        raw_response(&runner, "raw-many-custom-init").await
    })
    .await
    .expect("16 non-ping pre-commit frames with channel_cap=8 must not deadlock");
    let body = tokio::time::timeout(Duration::from_secs(2), collect_rx_bytes(response.body_rx))
        .await
        .unwrap();
    assert_eq!(body, expected);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(logs.usage.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn verified_quota_read_survives_short_followup_in_critical_band() {
    check_verified_quota_read("acct-vm1").await;
}

#[tokio::test]
async fn verified_quota_read_keeps_org_scoped_followup_warm() {
    check_verified_quota_read("claude:acct-vm1:team").await;
}

async fn check_verified_quota_read(account_key: &str) {
    use serde_json::json;
    let engine = sample_engine_with_claude_vm();
    let mut config = engine.config_snapshot().raw.clone();
    config.config_version = 2;
    config.anthropic_quota = Some(Default::default());
    config.nodes[0].account_session_key = Some(account_key.into());
    config.pools[0].queue_wait_ms = 0;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: 2,
                config_snapshot: config,
            })
            .applied
    );
    let hits = Arc::new(AtomicUsize::new(0));
    let (url, server) = spawn_mock_http_endpoint(
        StatusCode::OK, vec![("content-type", "text/event-stream")],
        vec![b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_quota\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":20,\"cache_read_input_tokens\":120000,\"output_tokens\":0}}}\n\n", MESSAGE_END],
        Arc::clone(&hits),
    ).await;
    let logs = Arc::new(MockLogSink::default());
    let runner = count_tokens_runner(
        &engine,
        url.trim_start_matches("http://").parse().unwrap(),
        None,
        Arc::clone(&logs),
    );
    let mut body = json!({"model":"claude-sonnet-4-6","max_tokens":64,"stream":true,
        "messages":[{"role":"user","content":"a".repeat(360_000)},
            {"role":"assistant","content":"ok"},{"role":"user","content":"continue"}]});
    let request = |id: &str, body: &serde_json::Value| {
        let mut ctx = raw_request(id);
        ctx.headers.insert(
            "x-session-id",
            HeaderValue::from_static("22222222-3333-4444-8555-666666666666"),
        );
        ctx.raw_body = Bytes::from(serde_json::to_vec(body).unwrap());
        ctx
    };
    let result = runner
        .execute_unified(request("warm", &body))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut stream) = result else {
        panic!("{result:?}");
    };
    while stream.body_rx.recv().await.is_some() {}
    let logged = logs.usage.lock().unwrap()[0].clone();
    assert_eq!(logged.account_id.as_deref(), Some("acct-vm1"));
    assert_eq!(logged.usage_account_id.as_deref(), Some("acct-vm1"));
    engine.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: "claude_vm:vm1".into(),
            quota_util_5h_pct: Some(82.0),
            ..Default::default()
        }],
    });
    body["stream"] = json!(false);
    body["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":"ok"}),
        json!({"role":"user","content":[{"type":"text","text":"继续","cache_control":{"type":"ephemeral"}}]})
    ]);
    let outcome = runner
        .execute_unified(request("follow", &body))
        .await
        .unwrap();
    assert!(
        matches!(&outcome, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK),
        "{outcome:?}"
    );
    body["messages"][0]["content"] = json!("b".repeat(360_000));
    // The only slot is guarded: PANEL_API answers a local 429 `quota_guard_request_too_large`.
    let outcome = runner
        .execute_unified(request("changed", &body))
        .await
        .unwrap();
    assert!(
        matches!(&outcome, UnifiedExecutionOutcome::Immediate(r)
        if r.status == StatusCode::TOO_MANY_REQUESTS
            && String::from_utf8_lossy(&r.body).contains("quota_guard_request_too_large")),
        "{outcome:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.abort();
}

/// Two Claude slots in the critical band (5h / 7d) plus a member whose node left the snapshot.
fn large_cold_guard_engine(vm1_max_concurrency: u32) -> Arc<SchedulerEngine> {
    let engine = sample_engine_with_claude_vm();
    let mut config = engine.config_snapshot().raw.clone();
    config.config_version = 2;
    config.anthropic_quota = Some(Default::default());
    config.nodes[0].capacity.max_concurrency = vm1_max_concurrency;
    let mut vm2 = config.nodes[0].clone();
    vm2.node_key = "claude_vm:vm2".into();
    vm2.node_id = "vm2".into();
    vm2.capacity.max_concurrency = 2;
    config.nodes.push(vm2);
    let pool = &mut config.pools[0];
    pool.queue_wait_ms = 0;
    pool.intra_tier_strategy = scheduler_proto::IntraTierStrategy::CacheFirst;
    pool.unbound_idle_first_window_seconds = 0;
    for (key, id) in [("claude_vm:vm2", "vm2"), ("claude_vm:vm-gone", "vm-gone")] {
        let mut member = pool.members[0].clone();
        member.node_key = key.into();
        member.node_id = id.into();
        member.member_order = 2;
        pool.members.push(member);
    }
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: 2,
                config_snapshot: config,
            })
            .applied
    );
    engine
}

fn set_quota_util(engine: &SchedulerEngine, node_key: &str, util_5h: f32, util_7d: f32) {
    engine.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: node_key.into(),
            quota_util_5h_pct: Some(util_5h),
            quota_util_7d_pct: Some(util_7d),
            ..Default::default()
        }],
    });
}

fn large_cold_request(id: &str, machine_id: Option<&str>) -> UnifiedRequestContext {
    let mut ctx = raw_request(id);
    ctx.headers.insert(
        "x-session-id",
        HeaderValue::from_static("33333333-4444-4555-8666-777777777777"),
    );
    ctx.device_id = machine_id.map(CompactString::from);
    ctx.raw_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-4-6", "max_tokens": 64, "stream": false,
            "messages": [{"role": "user", "content": "a".repeat(480_000)}]
        }))
        .unwrap(),
    );
    ctx
}

#[tokio::test]
async fn large_cold_guard_on_every_live_slot_returns_local_429_and_logs_it() {
    let engine = large_cold_guard_engine(2);
    set_quota_util(&engine, "claude_vm:vm1", 82.0, 10.0);
    set_quota_util(&engine, "claude_vm:vm2", 10.0, 77.0);
    let logs = Arc::new(MockLogSink::default());
    let runner = count_tokens_runner(
        &engine,
        "127.0.0.1:9".parse().unwrap(),
        None,
        Arc::clone(&logs),
    );
    let outcome = runner
        .execute_unified(large_cold_request("guard-429", None))
        .await
        .expect("the guard must be answered locally, not surfaced as a scheduler error");
    let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers.get(http::header::RETRY_AFTER).is_none());
    let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(
        body["error"]["code"], "quota_guard_request_too_large",
        "{body}"
    );
    assert_eq!(body["error"]["type"], "rate_limit_error", "{body}");

    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status, Some(429));
    assert_eq!(
        usage[0].error_code.as_deref(),
        Some("quota_guard_request_too_large")
    );
    let details = usage[0].error_details.as_deref().unwrap_or_default();
    assert!(
        details.contains("quota_guard_request_too_large") && details.contains("node_missing"),
        "original explain must stay in error_details: {details}"
    );
}

#[tokio::test]
async fn large_cold_guard_with_busy_machine_home_stays_retryable_pool_exhausted() {
    let engine = large_cold_guard_engine(1);
    // Bind machine m1 to vm1 and keep vm1 at 1/1 so it spills out of `order`.
    let held = engine
        .acquire(AcquireRequest {
            request_id: "hold-vm1".into(),
            origin_pool_id: "__virtual_claude__".into(),
            model: "claude-sonnet-4-6".into(),
            model_family: ModelFamily::Claude,
            session_id: "s-hold".into(),
            machine_id: Some("m1".into()),
            api_key_scope: ApiKeyScope {
                api_key_id: "ak_test".into(),
                allowed_pool_ids: vec!["__virtual_claude__".into()],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(held.selected_node.node_key, "claude_vm:vm1");
    engine.commit(scheduler_proto::CommitRequest {
        lease_id: held.lease_id.clone(),
    });
    set_quota_util(&engine, "claude_vm:vm2", 82.0, 10.0);
    let runner = count_tokens_runner(
        &engine,
        "127.0.0.1:9".parse().unwrap(),
        None,
        Arc::new(MockLogSink::default()),
    );
    let err = runner
        .execute_unified(large_cold_request("guard-busy", Some("m1")))
        .await
        .unwrap_err();
    let GatewayError::Schedule(
        sched_err @ scheduler_proto::ScheduleError::PoolExhausted { explain, .. },
    ) = &err
    else {
        panic!("{err:?}");
    };
    assert!(explain.order.is_empty(), "{explain:?}");
    assert!(
        explain
            .affinity
            .notes
            .iter()
            .any(|n| n.why == scheduler_proto::AffinityWhy::MachineHomeCapacitySpill),
        "{explain:?}"
    );
    assert!(sched_err.retry_after_sec().is_some());
}

#[tokio::test]
async fn large_cold_guard_with_a_resting_slot_stays_pool_exhausted() {
    let engine = large_cold_guard_engine(2);
    engine.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: "claude_vm:vm1".into(),
            active_hours_ok: Some(false),
            ..Default::default()
        }],
    });
    set_quota_util(&engine, "claude_vm:vm2", 82.0, 10.0);
    let runner = count_tokens_runner(
        &engine,
        "127.0.0.1:9".parse().unwrap(),
        None,
        Arc::new(MockLogSink::default()),
    );
    let err = runner
        .execute_unified(large_cold_request("guard-resting", None))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GatewayError::Schedule(scheduler_proto::ScheduleError::PoolExhausted { explain, .. })
            if explain.excluded.iter().any(|e| e.reason == scheduler_proto::ExcludeReason::InactiveHours)
                && explain.excluded.iter().any(|e| e.detail == "quota_guard_request_too_large")),
        "{err:?}"
    );
}

#[tokio::test]
async fn refused_tool_use_gets_one_recovery_only_when_soft_or_cut_off() {
    const TOOL_ID: &str = "toolu_01JUDJ0pmCmCWJlwNlU6wIay";
    for (convert, category, closed, recovers) in [
        (false, "reasoning_extraction", false, true),
        (false, "reasoning_extraction", true, true),
        (false, "cyber", false, true),
        (false, "cyber", true, false),
        (true, "reasoning_extraction", false, true),
        (true, "cyber", false, true),
        (true, "cyber", true, false),
    ] {
        let case = format!("convert={convert} category={category} closed={closed}");
        let (input, stop) = if closed {
            (
                r#"{\"command\":\"ls\"}"#,
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            )
        } else {
            (r#"{\"command\":\"cat brief.md"#, "")
        };
        let refused = Bytes::from(format!(
            "{start}event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{TOOL_ID}\",\"name\":\"Bash\",\"input\":{{}}}}}}\n\nevent: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{input}\"}}}}\n\n{stop}event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"refusal\",\"stop_details\":{{\"type\":\"refusal\",\"category\":\"{category}\"}}}},\"usage\":{{\"output_tokens\":9}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
            start = std::str::from_utf8(MESSAGE_START).unwrap(),
        ));
        let recovered = Bytes::from([MESSAGE_START, MESSAGE_END].concat());

        let hits = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server_hits = Arc::clone(&hits);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (hits, refused, recovered) =
                    (Arc::clone(&server_hits), refused.clone(), recovered.clone());
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let (hits, refused, recovered) =
                            (Arc::clone(&hits), refused.clone(), recovered.clone());
                        async move {
                            request.into_body().collect().await.unwrap();
                            let body = if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                                refused
                            } else {
                                recovered
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .header("content-type", "text/event-stream")
                                    .body(StreamBody::new(futures_util::stream::once(async move {
                                        Ok::<_, Infallible>(Frame::data(body))
                                    })))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let (runner, _, _, logs) = raw_sse_runner(url, SseMode::Realtime, false);
        let continuation = if convert {
            serde_json::json!({
                "model": "claude-sonnet-4-6", "stream": true, "max_tokens": 128,
                "messages": [
                    {"role": "user", "content": "hello"},
                    {"role": "assistant", "content": null, "tool_calls": [{"id": TOOL_ID, "type": "function", "function": {"name": "Bash", "arguments": "{}"}}]},
                    {"role": "tool", "tool_call_id": TOOL_ID, "content": "AI_InvalidToolInputError"}
                ]
            })
        } else {
            serde_json::json!({
                "model": "claude-sonnet-4-6", "stream": true, "max_tokens": 128,
                "messages": [
                    {"role": "user", "content": "hello"},
                    {"role": "assistant", "content": [{"type": "tool_use", "id": TOOL_ID, "name": "Bash", "input": {}}]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": TOOL_ID, "is_error": true, "content": "AI_InvalidToolInputError"}]}
                ]
            })
        };

        let mut upstream_hits = 0;
        for turn in 0..3 {
            let mut request = keepalive_request(convert, true);
            request.request_id = CompactString::from(format!("refused-tool-{turn}"));
            if turn > 0 {
                request.raw_body = Bytes::from(continuation.to_string());
            }
            let outcome =
                tokio::time::timeout(Duration::from_secs(5), runner.execute_unified(request))
                    .await
                    .unwrap()
                    .unwrap();
            let passes = turn == 0 || (turn == 1 && recovers);
            match outcome {
                UnifiedExecutionOutcome::Stream(response) => {
                    assert!(passes, "{case} turn {turn} must be blocked");
                    assert_eq!(response.status, StatusCode::OK, "{case} turn {turn}");
                    collect_rx_bytes(response.body_rx).await;
                }
                UnifiedExecutionOutcome::Immediate(response) => {
                    assert!(
                        !passes,
                        "{case} turn {turn}: {}",
                        String::from_utf8_lossy(&response.body)
                    );
                    assert_eq!(response.status, StatusCode::BAD_REQUEST, "{case}");
                }
                other => panic!("{case} turn {turn}: {other:?}"),
            }
            upstream_hits += usize::from(passes);
            assert_eq!(
                hits.load(Ordering::SeqCst),
                upstream_hits,
                "{case} turn {turn}"
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                while logs.usage.lock().unwrap().len() <= turn {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                logs.usage.lock().unwrap()[turn].final_state.as_deref()
                    == Some("tool_continuation_blocked"),
                !passes,
                "{case} turn {turn}"
            );
        }
        server.abort();
    }
}
