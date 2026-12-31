use super::*;
use crate::quota_headers::AnthropicQuotaPersistEvent;
use serde_json::{Value, json};

const MESSAGE_SSE: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"id\":\"msg_wrap\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":8,\"output_tokens\":0}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

struct Readings {
    reset_5h_sec: u64,
    reset_7d_sec: u64,
}

impl Readings {
    fn now() -> Self {
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Self {
            reset_5h_sec: now_sec + 3_600,
            reset_7d_sec: now_sec + 3 * 86_400,
        }
    }

    fn kernel_frame(&self) -> String {
        format!(
            "event: response_headers\ndata: {}\n\n",
            json!({"type":"response_headers","headers":{
                "anthropic-ratelimit-unified-5h-utilization": "0.42",
                "anthropic-ratelimit-unified-5h-reset": self.reset_5h_sec.to_string(),
                "anthropic-ratelimit-unified-5h-status": "allowed",
                "anthropic-ratelimit-unified-7d-utilization": "0.17",
                "anthropic-ratelimit-unified-7d-reset": self.reset_7d_sec.to_string(),
                "anthropic-ratelimit-unified-7d-status": "allowed",
                "anthropic-ratelimit-unified-representative-claim": "five_hour",
                "anthropic-ratelimit-unified-status": "allowed",
                "request-id": "req_wrap_4590",
            }})
        )
    }
}

struct Slot {
    engine: Arc<SchedulerEngine>,
    runner: FailoverRunner,
    persisted: Arc<Mutex<Vec<AnthropicQuotaPersistEvent>>>,
    _sock: TempSocketGuard,
    server: tokio::task::JoinHandle<()>,
}

async fn slot(dataplane: &str, head: Vec<(&'static str, String)>, body: String) -> Slot {
    let sock = unique_uds_path("wrap-quota");
    let listener = UnixListener::bind(&sock.0).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (head, body) = (head.clone(), body.clone());
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (head, body) = (head.clone(), body.clone());
                    async move {
                        let _ = req.into_body().collect().await;
                        let chunks: Vec<_> = body
                            .as_bytes()
                            .chunks(13)
                            .map(|p| Ok::<_, Infallible>(Frame::data(Bytes::copy_from_slice(p))))
                            .collect();
                        let mut resp = Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream");
                        for (k, v) in head {
                            resp = resp.header(k, v);
                        }
                        Ok::<_, Infallible>(
                            resp.body(StreamBody::new(futures_util::stream::iter(chunks)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    let token = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(token.clone(), Arc::from("tok-vm1"));
    fleet.vms.insert(
        "vm1".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("acc-1")),
            dataplane: dataplane.into(),
            kernel_socket: Some(sock.0.clone()),
            worker_token_file: Some(token),
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let persisted = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&persisted);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    )
    .with_anthropic_quota_persist_hook(Arc::new(move |ev| sink.lock().unwrap().push(ev)));
    Slot {
        engine,
        runner,
        persisted,
        _sock: sock,
        server,
    }
}

async fn turn(slot: &Slot, req_id: &str, stream: bool, max_tokens: u32) -> String {
    let raw = json!({"model":"claude-sonnet-4-6","stream":stream,"max_tokens":max_tokens,
        "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-1"}});
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let ctx = sample_unified_ctx(req_id, Bytes::from(raw.to_string()), headers);
    let body = match slot.runner.execute_unified(ctx).await.unwrap() {
        UnifiedExecutionOutcome::Stream(resp) if stream => {
            assert_eq!(resp.status, StatusCode::OK);
            String::from_utf8(collect_rx_bytes(resp.body_rx).await).unwrap()
        }
        UnifiedExecutionOutcome::Immediate(resp) if !stream => {
            assert_eq!(resp.status, StatusCode::OK, "{resp:?}");
            String::from_utf8(resp.body.to_vec()).unwrap()
        }
        other => panic!("unexpected outcome {other:?}"),
    };
    wait_until_zero_leases(&slot.engine, 2_000).await;
    assert_eq!(slot.engine.health().active_leases, 0);
    body
}

fn live_vm1(engine: &SchedulerEngine) -> scheduler_proto::LiveNodeSnapshot {
    engine
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap()
}

fn assert_client_body_is_clean(body: &str, stream: bool) {
    assert!(body.contains("hello"), "{body}");
    if stream {
        assert!(body.contains("message_stop"), "{body}");
    } else {
        let msg: Value = serde_json::from_str(body).unwrap();
        assert_eq!(msg["content"][0]["text"], "hello");
    }
    assert!(!body.contains("response_headers"), "{body}");
    assert!(!body.contains("anthropic-ratelimit"), "{body}");
    assert!(!body.contains("req_wrap_4590"), "{body}");
}

async fn wrap_inline_frame_feeds_scheduler_and_accounts_extra(stream: bool, max_tokens: u32) {
    let r = Readings::now();
    let slot = slot("wrap", vec![], format!("{MESSAGE_SSE}{}", r.kernel_frame())).await;
    let before = live_vm1(&slot.engine);
    assert!(before.quota_util_5h_pct.abs() < 0.01);

    let body = turn(&slot, "req-wrap-4590", stream, max_tokens).await;
    assert_client_body_is_clean(&body, stream);

    let live = live_vm1(&slot.engine);
    assert!((live.quota_util_5h_pct - 42.0).abs() < 0.01, "{live:?}");
    assert!((live.quota_util_7d_pct - 17.0).abs() < 0.01, "{live:?}");
    assert_eq!(live.quota_reset_7d_at_ms, Some(r.reset_7d_sec * 1000));

    let persisted = slot.persisted.lock().unwrap().clone();
    assert_eq!(persisted.len(), 1, "{persisted:?}");
    let ev = &persisted[0];
    assert_eq!(ev.vm_id, "vm1");
    assert_eq!(ev.account_id, "vm1");
    assert_eq!(ev.http_status, 200);
    assert!(ev.request_started_at_ms > 0 && ev.request_started_at_ms <= ev.sampled_at_ms);
    let five = ev.five_hour.as_ref().unwrap();
    assert_eq!(five.utilization, Some(0.42));
    assert_eq!(
        five.reset.as_deref(),
        Some(r.reset_5h_sec.to_string().as_str())
    );
    assert_eq!(five.status.as_deref(), Some("allowed"));
    let seven = ev.seven_day.as_ref().unwrap();
    assert_eq!(seven.utilization, Some(0.17));
    assert_eq!(
        seven.reset.as_deref(),
        Some(r.reset_7d_sec.to_string().as_str())
    );
    assert_eq!(ev.representative_claim.as_deref(), Some("five_hour"));
    slot.server.abort();
}

#[tokio::test]
async fn wrap_stream_raw_passthrough_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(true, 128_000).await;
}

#[tokio::test]
async fn wrap_stream_decoded_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(true, 128).await;
}

#[tokio::test]
async fn wrap_non_stream_native_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(false, 128_000).await;
}

#[tokio::test]
async fn wrap_non_stream_collected_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(false, 128).await;
}

#[tokio::test]
async fn crag_v2_head_reading_stays_single_source() {
    let r = Readings::now();
    let device_only = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{"x-device-id":"dev"}})
    );
    for stream in [true, false] {
        let slot = slot(
            "crag",
            vec![
                (
                    "anthropic-ratelimit-unified-5h-utilization",
                    "0.55".to_owned(),
                ),
                (
                    "anthropic-ratelimit-unified-5h-reset",
                    r.reset_5h_sec.to_string(),
                ),
            ],
            format!("{device_only}{MESSAGE_SSE}{}", r.kernel_frame()),
        )
        .await;
        let body = turn(&slot, "req-crag-4590", stream, 128_000).await;
        assert_client_body_is_clean(&body, stream);
        let live = live_vm1(&slot.engine);
        assert!((live.quota_util_5h_pct - 55.0).abs() < 0.01, "{live:?}");
        let persisted = slot.persisted.lock().unwrap().clone();
        assert_eq!(persisted.len(), 1, "{persisted:?}");
        assert_eq!(
            persisted[0].five_hour.as_ref().unwrap().utilization,
            Some(0.55)
        );
        assert!(persisted[0].seven_day.is_none());
        slot.server.abort();
    }
}

#[tokio::test]
async fn wrap_in_band_error_still_ingests_response_headers() {
    let r = Readings::now();
    let frame = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{
            "anthropic-ratelimit-unified-5h-utilization": "1.0",
            "anthropic-ratelimit-unified-5h-reset": r.reset_5h_sec.to_string(),
            "anthropic-ratelimit-unified-5h-status": "rejected",
            "anthropic-ratelimit-unified-status": "rejected",
            "retry-after": "60",
        }})
    );
    let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limited\",\"status\":429}}\n\n";
    for stream in [true, false] {
        let slot = slot("wrap", vec![], format!("{frame}{error}")).await;
        let raw = json!({"model":"claude-sonnet-4-6","stream":stream,"max_tokens":128_000,
            "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-1"}});
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let ctx = sample_unified_ctx("req-wrap-429", Bytes::from(raw.to_string()), headers);
        let body = match slot.runner.execute_unified(ctx).await.unwrap() {
            UnifiedExecutionOutcome::Stream(resp) => {
                String::from_utf8(collect_rx_bytes(resp.body_rx).await).unwrap()
            }
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_ne!(resp.status, StatusCode::OK, "{resp:?}");
                String::from_utf8(resp.body.to_vec()).unwrap()
            }
            other => panic!("unexpected outcome {other:?}"),
        };
        wait_until_zero_leases(&slot.engine, 2_000).await;
        assert!(!body.contains("response_headers"), "{body}");
        assert!(!body.contains("anthropic-ratelimit"), "{body}");

        let live = live_vm1(&slot.engine);
        assert!((live.quota_util_5h_pct - 100.0).abs() < 0.01, "{live:?}");
        let persisted = slot.persisted.lock().unwrap().clone();
        assert!(!persisted.is_empty());
        for ev in &persisted {
            let five = ev.five_hour.as_ref().unwrap();
            assert_eq!(five.utilization, Some(1.0));
            assert_eq!(five.status.as_deref(), Some("rejected"));
            assert_eq!(
                five.reset.as_deref(),
                Some(r.reset_5h_sec.to_string().as_str())
            );
        }
        slot.server.abort();
    }
}

#[tokio::test]
async fn wrap_short_lived_sse_429_with_allowed_5h_reset_uses_retry_after_not_5h_reset() {
    let r = Readings::now();
    let frame = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{
            "anthropic-ratelimit-unified-5h-utilization": "0.25",
            "anthropic-ratelimit-unified-5h-reset": (r.reset_5h_sec + 3 * 3_600).to_string(),
            "anthropic-ratelimit-unified-5h-status": "allowed",
            "anthropic-ratelimit-unified-7d-utilization": "0.10",
            "anthropic-ratelimit-unified-7d-reset": r.reset_7d_sec.to_string(),
            "anthropic-ratelimit-unified-7d-status": "allowed",
            "anthropic-ratelimit-unified-status": "allowed",
            "retry-after": "5",
        }})
    );
    let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limited\",\"status\":429}}\n\n";

    let sock1 = unique_uds_path("wrap-short-429-vm1");
    let listener1 = UnixListener::bind(&sock1.0).unwrap();
    let body1 = format!("{frame}{error}");
    let server1 = tokio::spawn(async move {
        while let Ok((stream, _)) = listener1.accept().await {
            let body1 = body1.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let body1 = body1.clone();
                    async move {
                        let _ = req.into_body().collect().await;
                        let chunks: Vec<_> = body1
                            .as_bytes()
                            .chunks(19)
                            .map(|p| Ok::<_, Infallible>(Frame::data(Bytes::copy_from_slice(p))))
                            .collect();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(StreamBody::new(futures_util::stream::iter(chunks)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    let sock2 = unique_uds_path("wrap-short-429-vm2");
    let listener2 = UnixListener::bind(&sock2.0).unwrap();
    let body2 = format!("{MESSAGE_SSE}{}", r.kernel_frame());
    let server2 =
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener2.accept().await {
                let body2 = body2.clone();
                tokio::spawn(async move {
                    let svc =
                        service_fn(move |req: Request<Incoming>| {
                            let body2 = body2.clone();
                            async move {
                                let _ = req.into_body().collect().await;
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/event-stream")
                                        .body(StreamBody::new(futures_util::stream::iter(vec![
                                            Ok::<_, Infallible>(Frame::data(Bytes::from(body2))),
                                        ])))
                                        .unwrap(),
                                )
                            }
                        });
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

    let tok1 = PathBuf::from("/virtual/vm1/internal.token");
    let tok2 = PathBuf::from("/virtual/vm2/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(tok1.clone(), Arc::from("tok-vm1"));
    fleet.tokens.insert(tok2.clone(), Arc::from("tok-vm2"));
    fleet.vms.insert(
        "vm1".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("acc-1")),
            dataplane: "wrap".into(),
            kernel_socket: Some(sock1.0.clone()),
            worker_token_file: Some(tok1),
            ..Default::default()
        }),
    );
    fleet.vms.insert(
        "vm2".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm2"),
            node_key: CompactString::const_new("claude_vm:vm2"),
            account_id: Some(CompactString::const_new("acc-2")),
            dataplane: "wrap".into(),
            kernel_socket: Some(sock2.0.clone()),
            worker_token_file: Some(tok2),
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mk_node = |id: &str, tier: u16| BackendNodeConfig {
        node_key: CompactString::from(format!("claude_vm:{id}")),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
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
    };
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![mk_node("vm1", 2), mk_node("vm2", 1)],
        pools: vec![PoolConfig {
            id: CompactString::const_new("__virtual_claude__"),
            slug: CompactString::const_new("__virtual_claude__"),
            members: vec![
                PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm1"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                },
                PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm2"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm2"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 2,
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let now_before = engine.now_ms();
    let raw = json!({"model":"claude-sonnet-4-6","stream":true,"max_tokens":128_000,
        "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-short-429"}});
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let ctx = sample_unified_ctx("req-short-429", Bytes::from(raw.to_string()), headers);
    let resp = match runner.execute_unified(ctx).await.unwrap() {
        UnifiedExecutionOutcome::Stream(resp) => resp,
        other => panic!("expected failover stream from vm2, got {other:?}"),
    };
    let _body = collect_rx_bytes(resp.body_rx).await;
    wait_until_zero_leases(&engine, 2_000).await;

    let vm1 = live_vm1(&engine);
    assert!((vm1.quota_util_5h_pct - 25.0).abs() < 0.01, "{vm1:?}");
    let cooldown_until = vm1
        .model_cooldowns
        .iter()
        .map(|m| m.cooldown_until_ms)
        .max()
        .unwrap_or(vm1.node_cooldown_until_ms);
    assert!(
        cooldown_until >= now_before + 4_000,
        "expected ~5s Retry-After cooldown on vm1, got cooldown_until={cooldown_until} now={now_before} vm1={vm1:?}"
    );
    assert!(
        cooldown_until <= now_before + 30_000,
        "allowed 5h reset hours away must NOT cool down vm1 for hours: cooldown_until={cooldown_until} now={now_before} vm1={vm1:?}"
    );
    server1.abort();
    server2.abort();
}

#[tokio::test]
async fn non_2xx_sse_response_headers_records_actual_http_status_not_200() {
    let r = Readings::now();
    let frame = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{
            "anthropic-ratelimit-unified-5h-utilization": "1.0",
            "anthropic-ratelimit-unified-5h-reset": r.reset_5h_sec.to_string(),
            "anthropic-ratelimit-unified-5h-status": "rejected",
            "anthropic-ratelimit-unified-status": "rejected",
        }})
    );
    let sock = unique_uds_path("wrap-non2xx");
    let listener = UnixListener::bind(&sock.0).unwrap();
    let body = format!(
        "{frame}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"rate_limit_error\",\"message\":\"rate limited\"}}}}\n\n"
    );
    let server =
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let svc =
                        service_fn(move |req: Request<Incoming>| {
                            let body = body.clone();
                            async move {
                                let _ = req.into_body().collect().await;
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::TOO_MANY_REQUESTS)
                                        .header("content-type", "text/event-stream")
                                        .body(StreamBody::new(futures_util::stream::iter(vec![
                                            Ok::<_, Infallible>(Frame::data(Bytes::from(body))),
                                        ])))
                                        .unwrap(),
                                )
                            }
                        });
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

    let token = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(token.clone(), Arc::from("tok-vm1"));
    fleet.vms.insert(
        "vm1".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("acc-1")),
            dataplane: "wrap".into(),
            kernel_socket: Some(sock.0.clone()),
            worker_token_file: Some(token),
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let persisted = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&persisted);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    )
    .with_anthropic_quota_persist_hook(Arc::new(move |ev| sink.lock().unwrap().push(ev)));

    let raw = json!({"model":"claude-sonnet-4-6","stream":true,"max_tokens":128_000,
        "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-429"}});
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let ctx = sample_unified_ctx("req-non2xx-429", Bytes::from(raw.to_string()), headers);
    let _ = runner.execute_unified(ctx).await.unwrap();
    wait_until_zero_leases(&engine, 2_000).await;

    let persisted = persisted.lock().unwrap().clone();
    assert!(!persisted.is_empty());
    assert!(
        persisted.iter().all(|ev| ev.http_status == 429),
        "non-2xx response_headers tap must not record http_status=200: {persisted:?}"
    );
    server.abort();
}

#[tokio::test]
async fn wrap_rejected_5h_without_reset_and_allowed_7d_6day_reset_uses_retry_after_60s() {
    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let six_day_reset_sec = now_sec + 6 * 86_400;
    let frame = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{
            "anthropic-ratelimit-unified-5h-status": "rejected",
            "anthropic-ratelimit-unified-7d-status": "allowed",
            "anthropic-ratelimit-unified-7d-utilization": "0.20",
            "anthropic-ratelimit-unified-7d-reset": six_day_reset_sec.to_string(),
            "anthropic-ratelimit-unified-status": "rejected",
            "retry-after": "60",
        }})
    );
    let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limited\",\"status\":429}}\n\n";
    let slot = slot("wrap", vec![], format!("{frame}{error}")).await;
    let now_before = slot.engine.now_ms();
    let raw = json!({"model":"claude-sonnet-4-6","stream":true,"max_tokens":128_000,
        "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-mixed-5h"}});
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let ctx = sample_unified_ctx("req-mixed-5h", Bytes::from(raw.to_string()), headers);
    let _ = slot.runner.execute_unified(ctx).await.unwrap();
    wait_until_zero_leases(&slot.engine, 2_000).await;

    let vm1 = live_vm1(&slot.engine);
    let cooldown_until = vm1.node_cooldown_until_ms.max(
        vm1.model_cooldowns
            .iter()
            .map(|m| m.cooldown_until_ms)
            .max()
            .unwrap_or(0),
    );
    assert!(
        cooldown_until >= now_before + 50_000,
        "expected ~60s Retry-After cooldown on vm1, got cooldown_until={cooldown_until} now={now_before} vm1={vm1:?}"
    );
    assert!(
        cooldown_until <= now_before + 120_000,
        "allowed 7d 6-day reset must NOT cool down vm1 for 6 days: cooldown_until={cooldown_until} now={now_before} vm1={vm1:?}"
    );
    slot.server.abort();
}

#[tokio::test]
async fn wrap_native_non_stream_and_non_2xx_preserve_fable_scope_and_retry_after() {
    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let fable_reset_sec = now_sec + 3_600;
    let frame = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{
            "anthropic-ratelimit-unified-5h-status": "allowed",
            "anthropic-ratelimit-unified-5h-utilization": "0.10",
            "anthropic-ratelimit-unified-7d-status": "allowed",
            "anthropic-ratelimit-unified-7d-utilization": "0.20",
            "anthropic-ratelimit-unified-7d_oi-status": "rejected",
            "anthropic-ratelimit-unified-7d_oi-utilization": "1.0",
            "anthropic-ratelimit-unified-7d_oi-reset": fable_reset_sec.to_string(),
            "anthropic-ratelimit-unified-representative-claim": "seven_day_overage_included",
            "retry-after": "37",
        }})
    );
    let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limited\",\"status\":429}}\n\n";

    {
        let slot = slot("wrap", vec![], format!("{frame}{error}")).await;
        let raw = json!({"model":"claude-sonnet-4-6","stream":false,"max_tokens":128_000,
            "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-fable-ns"}});
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let ctx = sample_unified_ctx("req-fable-ns", Bytes::from(raw.to_string()), headers);
        let resp = match slot.runner.execute_unified(ctx).await.unwrap() {
            UnifiedExecutionOutcome::Immediate(resp) => resp,
            other => panic!("expected Immediate error response, got {other:?}"),
        };
        wait_until_zero_leases(&slot.engine, 2_000).await;
        assert_eq!(
            resp.headers
                .get(http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("37"),
            "native non-streaming must preserve frame Retry-After instead of defaulting to 5s"
        );
        let vm1 = live_vm1(&slot.engine);
        assert_eq!(
            vm1.node_cooldown_until_ms, 0,
            "7d_oi rejection must stay scoped to group:fable, not cool the whole node: {vm1:?}"
        );
        assert!(
            vm1.model_cooldowns
                .iter()
                .any(|m| m.model_scope == "group:fable"),
            "expected group:fable cooldown on vm1: {vm1:?}"
        );
        slot.server.abort();
    }

    {
        let sock = unique_uds_path("wrap-fable-non2xx");
        let listener = UnixListener::bind(&sock.0).unwrap();
        let body = format!("{frame}{error}");
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let svc =
                        service_fn(move |req: Request<Incoming>| {
                            let body = body.clone();
                            async move {
                                let _ = req.into_body().collect().await;
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::TOO_MANY_REQUESTS)
                                        .header("content-type", "text/event-stream")
                                        .body(StreamBody::new(futures_util::stream::iter(vec![
                                            Ok::<_, Infallible>(Frame::data(Bytes::from(body))),
                                        ])))
                                        .unwrap(),
                                )
                            }
                        });
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        let token = PathBuf::from("/virtual/vm1/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet.tokens.insert(token.clone(), Arc::from("tok-vm1"));
        fleet.vms.insert(
            "vm1".into(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm1"),
                node_key: CompactString::const_new("claude_vm:vm1"),
                account_id: Some(CompactString::const_new("acc-1")),
                dataplane: "wrap".into(),
                kernel_socket: Some(sock.0.clone()),
                worker_token_file: Some(token),
                ..Default::default()
            }),
        );
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                fleet,
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );
        let raw = json!({"model":"claude-sonnet-4-6","stream":true,"max_tokens":128_000,
            "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-fable-429"}});
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let ctx = sample_unified_ctx("req-fable-non2xx", Bytes::from(raw.to_string()), headers);
        let resp = match runner.execute_unified(ctx).await.unwrap() {
            UnifiedExecutionOutcome::Immediate(resp) => resp,
            other => panic!("expected Immediate error response, got {other:?}"),
        };
        wait_until_zero_leases(&engine, 2_000).await;
        assert_eq!(
            resp.headers
                .get(http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("37"),
            "non-2xx 429 must preserve frame Retry-After instead of defaulting to 5s"
        );
        let vm1 = live_vm1(&engine);
        assert_eq!(
            vm1.node_cooldown_until_ms, 0,
            "7d_oi rejection on non-2xx 429 must stay scoped to group:fable: {vm1:?}"
        );
        assert!(
            vm1.model_cooldowns
                .iter()
                .any(|m| m.model_scope == "group:fable"),
            "expected group:fable cooldown on vm1: {vm1:?}"
        );
        server.abort();
    }
}

#[tokio::test]
async fn wrap_cold_slot_rejected_5h_without_reset_recovers_after_retry_after_under_anthropic_quota_gate()
 {
    let t0_ms: u64 = 1_900_000_000_000;
    let t0_sec = t0_ms / 1000;
    let six_day_reset_sec = t0_sec + 6 * 86_400;
    let clock = Arc::new(scheduler_core::ManualClock::new(t0_ms));

    let frame = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{
            "anthropic-ratelimit-unified-5h-status": "rejected",
            "anthropic-ratelimit-unified-7d-status": "allowed",
            "anthropic-ratelimit-unified-7d-utilization": "0.20",
            "anthropic-ratelimit-unified-7d-reset": six_day_reset_sec.to_string(),
            "anthropic-ratelimit-unified-status": "rejected",
            "retry-after": "60",
        }})
    );
    let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limited\",\"status\":429}}\n\n";

    let sock = unique_uds_path("wrap-cold-5h-noreset");
    let listener = UnixListener::bind(&sock.0).unwrap();
    let body = format!("{frame}{error}");
    let server =
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let svc =
                        service_fn(move |req: Request<Incoming>| {
                            let body = body.clone();
                            async move {
                                let _ = req.into_body().collect().await;
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/event-stream")
                                        .body(StreamBody::new(futures_util::stream::iter(vec![
                                            Ok::<_, Infallible>(Frame::data(Bytes::from(body))),
                                        ])))
                                        .unwrap(),
                                )
                            }
                        });
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

    let token = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(token.clone(), Arc::from("tok-vm1"));
    fleet.vms.insert(
        "vm1".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("acc-1")),
            dataplane: "wrap".into(),
            kernel_socket: Some(sock.0.clone()),
            worker_token_file: Some(token),
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    let key = CompactString::const_new("claude_vm:vm1");
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![BackendNodeConfig {
            node_key: key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm1"),
            provider: Provider::Anthropic,
            protocol: None,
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
        }],
        pools: vec![PoolConfig {
            id: CompactString::const_new("__virtual_claude__"),
            members: vec![PoolMemberConfig {
                node_key: key,
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm1"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 1,
            }],
            queue_wait_ms: 0,
            recovery_wait_ms: 0,
            ..Default::default()
        }],
        anthropic_quota: Some(scheduler_proto::AnthropicQuotaPolicy::default()),
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let raw = json!({"model":"claude-sonnet-4-6","stream":true,"max_tokens":128_000,
        "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-cold-5h"}});
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let ctx = sample_unified_ctx("req-cold-5h", Bytes::from(raw.to_string()), headers);
    let _ = runner.execute_unified(ctx).await.unwrap();
    wait_until_zero_leases(&engine, 2_000).await;

    let during = live_vm1(&engine);
    assert!(
        (during.quota_util_5h_pct - 100.0).abs() < 0.01,
        "{during:?}"
    );
    assert_eq!(during.quota_reset_7d_at_ms, Some(six_day_reset_sec * 1000));

    clock.advance_ms(61_000);
    let after = live_vm1(&engine);
    assert!(
        after.quota_util_5h_pct < 1.0,
        "no-reset rejected 5h reading must expire after Retry-After window, got {after:?}"
    );
    let acq: scheduler_proto::AcquireRequest = serde_json::from_value(json!({
        "request_id": "req-cold-5h-after",
        "origin_pool_id": "__virtual_claude__",
        "api_key_scope": { "api_key_id": "ak_1", "allowed_pool_ids": ["__virtual_claude__"] },
        "model": "claude-sonnet-4-6",
        "session_id": "sess-cold-5h-after",
        "skip_session_gate": true
    }))
    .unwrap();
    let lease = engine
        .acquire(acq)
        .await
        .expect("cold slot must acquire again once 60s Retry-After window elapses");
    assert_eq!(lease.selected_node.node_key.as_str(), "claude_vm:vm1");
    engine.release(scheduler_proto::ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: scheduler_proto::ReleaseOutcome::Ok,
        ..Default::default()
    });

    let real_5h_reset_sec = (engine.now_ms() / 1000) + 7_200;
    let mut real_hdrs = HeaderMap::new();
    real_hdrs.insert(
        "anthropic-ratelimit-unified-5h-status",
        HeaderValue::from_static("rejected"),
    );
    real_hdrs.insert(
        "anthropic-ratelimit-unified-5h-reset",
        HeaderValue::from_str(&real_5h_reset_sec.to_string()).unwrap(),
    );
    real_hdrs.insert("retry-after", HeaderValue::from_static("60"));
    let _ = crate::quota_headers::apply_upstream_response_telemetry(
        &engine,
        CompactString::const_new("claude_vm:vm1"),
        StatusCode::TOO_MANY_REQUESTS,
        &real_hdrs,
        None,
    );
    clock.advance_ms(61_000);
    let still_gated = live_vm1(&engine);
    assert!(
        (still_gated.quota_util_5h_pct - 100.0).abs() < 0.01,
        "real upstream 5h reset must remain strictly enforced past Retry-After: {still_gated:?}"
    );
    server.abort();
}

#[tokio::test]
async fn wrap_cold_slot_rejected_fable_7d_oi_without_reset_recovers_after_retry_after_under_fable_7d_gate()
 {
    let t0_ms: u64 = 1_900_000_000_000;
    let t0_sec = t0_ms / 1000;
    let clock = Arc::new(scheduler_core::ManualClock::new(t0_ms));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    let mut policy = scheduler_proto::AnthropicQuotaPolicy::default();
    policy.quota.fable_7d_gate = true;
    let key = CompactString::const_new("claude_vm:vm1");
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-fable"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: key.clone(),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm1"),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: Some(CompactString::const_new("max")),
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: key.clone(),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm1"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                ..Default::default()
            }],
            anthropic_quota: Some(policy),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "anthropic-ratelimit-unified-5h-status",
        HeaderValue::from_static("allowed"),
    );
    hdrs.insert(
        "anthropic-ratelimit-unified-5h-utilization",
        HeaderValue::from_static("0.10"),
    );
    hdrs.insert(
        "anthropic-ratelimit-unified-7d-status",
        HeaderValue::from_static("allowed"),
    );
    hdrs.insert(
        "anthropic-ratelimit-unified-7d-utilization",
        HeaderValue::from_static("0.20"),
    );
    hdrs.insert(
        "anthropic-ratelimit-unified-7d_oi-status",
        HeaderValue::from_static("rejected"),
    );
    hdrs.insert("retry-after", HeaderValue::from_static("60"));

    let _ = crate::quota_headers::apply_upstream_response_telemetry(
        &engine,
        key.clone(),
        StatusCode::TOO_MANY_REQUESTS,
        &hdrs,
        None,
    );

    let fable_req = |id: &str| -> scheduler_proto::AcquireRequest {
        serde_json::from_value(json!({
            "request_id": id,
            "origin_pool_id": "__virtual_claude__",
            "api_key_scope": { "api_key_id": "ak_1", "allowed_pool_ids": ["__virtual_claude__"] },
            "model": "claude-fable-5",
            "is_fable_model": true,
            "session_id": id,
            "skip_session_gate": true
        }))
        .unwrap()
    };

    assert!(
        engine.acquire(fable_req("fable-during")).await.is_err(),
        "Fable must be gated during the 60s Retry-After hold"
    );

    clock.advance_ms(61_000);
    let lease = engine
        .acquire(fable_req("fable-after"))
        .await
        .expect("reset-less rejected 7d_oi must expire after 60s Retry-After so Fable can acquire");
    assert_eq!(lease.selected_node.node_key.as_str(), "claude_vm:vm1");
    engine.release(scheduler_proto::ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: scheduler_proto::ReleaseOutcome::Ok,
        ..Default::default()
    });

    let mut real_hdrs = hdrs.clone();
    real_hdrs.insert(
        "anthropic-ratelimit-unified-7d_oi-reset",
        HeaderValue::from_str(&(t0_sec + 7_200).to_string()).unwrap(),
    );
    let _ = crate::quota_headers::apply_upstream_response_telemetry(
        &engine,
        key,
        StatusCode::TOO_MANY_REQUESTS,
        &real_hdrs,
        None,
    );
    clock.advance_ms(61_000);
    assert!(
        engine.acquire(fable_req("fable-real-reset")).await.is_err(),
        "real upstream 7d_oi reset must remain strictly enforced past Retry-After"
    );
}
