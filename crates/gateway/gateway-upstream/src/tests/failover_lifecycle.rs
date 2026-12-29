use super::*;

pub(super) async fn failover_pre_commit_switch_across_two_nodes_and_account_cap() {
    let h1 = Arc::new(AtomicUsize::new(0));
    let h2 = Arc::new(AtomicUsize::new(0));
    let h3 = Arc::new(AtomicUsize::new(0));

    // ep1 returns 429 + 5h=99% quota header; ep2 returns 200 SSE stream; ep3 is unused.
    let (url1, t1) = spawn_mock_http_endpoint(
        StatusCode::TOO_MANY_REQUESTS,
        vec![
            ("anthropic-ratelimit-unified-5h-utilization", "0.99"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("retry-after", "30"),
        ],
        vec![br#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited"}}"#],
        Arc::clone(&h1),
    )
    .await;
    let (url2, t2) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![
            ("content-type", "text/event-stream"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.25"),
        ],
        vec![
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s1\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ],
        Arc::clone(&h2),
    )
    .await;
    let (url3, t3) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        vec![b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"],
        Arc::clone(&h3),
    )
    .await;

    let engine = engine_with_api_endpoints(&["ep1", "ep2", "ep3"]);
    let mut fleet = MockFleetStore::default();
    for (id, url) in [("ep1", url1), ("ep2", url2), ("ep3", url3)] {
        fleet.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let auth_store = Arc::new(MockAuthStore::default());
    let log_sink = Arc::new(MockLogSink::default());
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        auth_store.clone(),
        Arc::clone(&fleet_arc),
        log_sink.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            max_accounts_per_request: 2,
            max_account_switches: 2,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );

    let out = runner
        .execute_unified(sample_unified_stream_ctx(
            "req-switch-1",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("failover should succeed on ep2");
    let UnifiedExecutionOutcome::Stream(resp) = out else {
        panic!("expected Stream outcome, got {out:?}");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.selected_node.as_deref(), Some("api_endpoint:ep2"));
    let body = collect_rx_bytes(resp.body_rx).await;
    assert!(String::from_utf8_lossy(&body).contains("message_stop"));

    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(h1.load(Ordering::SeqCst), 1);
    assert_eq!(h2.load(Ordering::SeqCst), 1);
    assert_eq!(h3.load(Ordering::SeqCst), 0);

    // Passive quota write-back updated both ep1 (99%) and ep2 (25%) via DataPlane.
    let live = engine.live_snapshot();
    let ep1_snap = live
        .nodes
        .iter()
        .find(|n| n.node_key == "api_endpoint:ep1")
        .unwrap();
    let ep2_snap = live
        .nodes
        .iter()
        .find(|n| n.node_key == "api_endpoint:ep2")
        .unwrap();
    assert!((ep1_snap.quota_util_5h_pct - 99.0).abs() < 0.01);
    assert!((ep2_snap.quota_util_5h_pct - 25.0).abs() < 0.01);

    // Telemetry + billing + inflight cleanup verified.
    assert_eq!(log_sink.attempts.lock().unwrap().len(), 2);
    assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
    assert!(log_sink.inflight.lock().unwrap().is_empty());
    assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);

    t1.abort();
    t2.abort();
    t3.abort();
}

pub(super) async fn fable_7d_oi_429_cools_only_group_fable_on_the_node_and_fails_over() {
    let h1 = Arc::new(AtomicUsize::new(0));
    let h2 = Arc::new(AtomicUsize::new(0));
    let reset = "4102444800"; // 2100-01-01T00:00:00Z, far beyond any ladder step

    // ep1: Fable window rejected, 5h/7d still allowed. ep2: healthy.
    let (url1, t1) = spawn_mock_http_endpoint(
        StatusCode::TOO_MANY_REQUESTS,
        vec![
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.0"),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.55"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
            ("anthropic-ratelimit-unified-7d_oi-reset", reset),
            (
                "anthropic-ratelimit-unified-representative-claim",
                "seven_day_overage_included",
            ),
        ],
        vec![br#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#],
        Arc::clone(&h1),
    )
    .await;
    let (url2, t2) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        vec![
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_f1\",\"model\":\"claude-fable-5-2\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ],
        Arc::clone(&h2),
    )
    .await;

    let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
    let mut fleet = MockFleetStore::default();
    for (id, url) in [("ep1", url1), ("ep2", url2)] {
        fleet.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            max_accounts_per_request: 2,
            max_account_switches: 2,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );

    let out = runner
        .execute_unified(sample_unified_stream_ctx(
            "req-fable-oi-1",
            "claude-fable-5-2",
        ))
        .await
        .expect("Fable request must fail over to ep2");
    let UnifiedExecutionOutcome::Stream(resp) = out else {
        panic!("expected Stream outcome, got {out:?}");
    };
    assert_eq!(resp.selected_node.as_deref(), Some("api_endpoint:ep2"));
    let _ = collect_rx_bytes(resp.body_rx).await;
    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(h1.load(Ordering::SeqCst), 1);

    // ep1 is cooled for the Fable family only: the node itself stays open.
    let live = engine.live_snapshot();
    let ep1 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "api_endpoint:ep1")
        .unwrap();
    assert_eq!(
        ep1.node_cooldown_until_ms, 0,
        "node-wide cooldown must not be set"
    );
    assert_eq!(ep1.active_model_cooldowns, 1);
    assert_eq!(ep1.model_cooldowns[0].model_scope, "group:fable");

    t1.abort();
    t2.abort();
}

pub(super) async fn failover_respects_max_accounts_per_request_cap() {
    let h1 = Arc::new(AtomicUsize::new(0));
    let h2 = Arc::new(AtomicUsize::new(0));
    let h3 = Arc::new(AtomicUsize::new(0));

    let (url1, t1) = spawn_mock_http_endpoint(
        StatusCode::from_u16(529).unwrap(),
        vec![],
        vec![br#"{"type":"error","error":{"type":"overloaded_error","message":"busy 1"}}"#],
        Arc::clone(&h1),
    )
    .await;
    let (url2, t2) = spawn_mock_http_endpoint(
        StatusCode::from_u16(529).unwrap(),
        vec![],
        vec![br#"{"type":"error","error":{"type":"overloaded_error","message":"busy 2"}}"#],
        Arc::clone(&h2),
    )
    .await;
    let (url3, t3) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![],
        vec![b"data: {\"type\":\"message_stop\"}\n\n"],
        Arc::clone(&h3),
    )
    .await;

    let engine = engine_with_api_endpoints(&["ep1", "ep2", "ep3"]);
    let mut fleet = MockFleetStore::default();
    for (id, url) in [("ep1", url1), ("ep2", url2), ("ep3", url3)] {
        fleet.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            max_accounts_per_request: 2,
            max_account_switches: 3,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );

    let out = runner
        .execute_unified(sample_unified_stream_ctx("req-cap-1", "claude-sonnet-4-6"))
        .await
        .expect("should return terminal pool error response");
    let status = match out {
        UnifiedExecutionOutcome::Immediate(resp) => resp.status,
        UnifiedExecutionOutcome::Stream(resp) => resp.status,
        UnifiedExecutionOutcome::FallbackToNode => panic!("unexpected FallbackToNode"),
    };
    assert!(
        matches!(status.as_u16(), 429 | 503 | 529),
        "expected terminal 429/503/529 pool error, got {status}"
    );
    assert_eq!(h1.load(Ordering::SeqCst), 1);
    assert_eq!(h2.load(Ordering::SeqCst), 1);
    // Hard cap: max_accounts_per_request = 2 -> ep3 MUST NOT be called!
    assert_eq!(h3.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    t1.abort();
    t2.abort();
    t3.abort();
}

pub(super) async fn failover_post_commit_realtime_stops_switch() {
    use tokio::io::AsyncWriteExt;

    // ep1 writes HTTP 200 chunked headers + first SSE chunk, then drops TCP mid-chunk (invalid EOF)!
    let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = listener1.local_addr().unwrap();
    let h1 = Arc::new(AtomicUsize::new(0));
    let srv_h1 = Arc::clone(&h1);
    let t1 = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener1.accept().await {
            srv_h1.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let first_chunk = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_commit\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                    first_chunk.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(first_chunk).await;
                let _ = sock.write_all(b"\r\n").await;
                let _ = sock.flush().await;
                // Give client time to commit on first chunk, then drop without terminating `0\r\n\r\n`!
                tokio::time::sleep(Duration::from_millis(30)).await;
                drop(sock);
            });
        }
    });

    let h2 = Arc::new(AtomicUsize::new(0));
    let (url2, t2) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        vec![b"data: {\"type\":\"message_stop\"}\n\n"],
        Arc::clone(&h2),
    )
    .await;

    let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
    let mut fleet = MockFleetStore::default();
    fleet.endpoints.insert(
        "ep1".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: format!("http://{addr1}"),
            api_key: "sk-1".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    fleet.endpoints.insert(
        "ep2".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep2"),
            node_key: CompactString::const_new("api_endpoint:ep2"),
            base_url: url2,
            api_key: "sk-2".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );

    let log_sink = Arc::new(MockLogSink::default());
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        log_sink.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            delivery_mode: SseMode::Realtime,
            ..Default::default()
        },
    );

    let out = runner
        .execute_unified(sample_unified_stream_ctx(
            "req-commit-1",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("realtime should commit and return 200 stream");
    let UnifiedExecutionOutcome::Stream(resp) = out else {
        panic!("expected Stream outcome, got {out:?}");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.selected_node.as_deref(), Some("api_endpoint:ep1"));

    let body = collect_rx_bytes(resp.body_rx).await;
    assert!(String::from_utf8_lossy(&body).contains("message_start"));

    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(engine.health().active_leases, 0);
    // Commit-stops-switch: ep2 MUST NOT be called after ep1 committed!
    assert_eq!(h1.load(Ordering::SeqCst), 1);
    assert_eq!(h2.load(Ordering::SeqCst), 0);

    let attempts = log_sink.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].downstream_committed, Some(1));
    assert_eq!(attempts[0].terminal_state.as_deref(), Some("incomplete"));

    t1.abort();
    t2.abort();
}

pub(super) async fn failover_upstream_400_and_refusal_are_non_retryable() {
    let h1 = Arc::new(AtomicUsize::new(0));
    let h2 = Arc::new(AtomicUsize::new(0));
    let (url1, t1) = spawn_mock_http_endpoint(
        StatusCode::BAD_REQUEST,
        vec![("content-type", "application/json")],
        vec![br#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: invalid"}}"#],
        Arc::clone(&h1),
    )
    .await;
    let (url2, t2) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![],
        vec![b"data: {}\n\n"],
        Arc::clone(&h2),
    )
    .await;

    let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
    let mut fleet = MockFleetStore::default();
    for (id, url) in [("ep1", url1), ("ep2", url2)] {
        fleet.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let log_sink = Arc::new(MockLogSink::default());
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        log_sink.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let out = runner
        .execute_unified(sample_unified_stream_ctx("req-400-1", "claude-sonnet-4-6"))
        .await
        .expect("400 should be returned directly");
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected Immediate 400 response, got {out:?}");
    };
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(h1.load(Ordering::SeqCst), 1);
    assert_eq!(h2.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert!(log_sink.inflight.lock().unwrap().is_empty());

    // Refusal 400 also must not retry.
    let h_ref1 = Arc::new(AtomicUsize::new(0));
    let h_ref2 = Arc::new(AtomicUsize::new(0));
    let (url_r1, tr1) = spawn_mock_http_endpoint(
        StatusCode::BAD_REQUEST,
        vec![("content-type", "application/json")],
        vec![br#"{"type":"error","error":{"type":"invalid_request_error","code":"refusal_guard","message":"violate our usage policy"}}"#],
        Arc::clone(&h_ref1),
    )
    .await;
    let (url_r2, tr2) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![],
        vec![b"data: {}\n\n"],
        Arc::clone(&h_ref2),
    )
    .await;
    let engine_r = engine_with_api_endpoints(&["ep1", "ep2"]);
    let mut fleet_r = MockFleetStore::default();
    for (id, url) in [("ep1", url_r1), ("ep2", url_r2)] {
        fleet_r.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let log_r = Arc::new(MockLogSink::default());
    let fleet_r_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_r);
    let runner_r = FailoverRunner::new(
        Arc::clone(&engine_r),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_r_arc),
        log_r.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_r_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let out_r = runner_r
        .execute_unified(sample_unified_stream_ctx(
            "req-refusal-1",
            "claude-sonnet-4-6",
        ))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_r) = out_r else {
        panic!("expected Immediate 400 refusal response, got {out_r:?}");
    };
    assert_eq!(resp_r.status, StatusCode::BAD_REQUEST);
    assert_eq!(h_ref1.load(Ordering::SeqCst), 1);
    assert_eq!(h_ref2.load(Ordering::SeqCst), 0);
    assert_eq!(engine_r.health().active_leases, 0);
    assert_eq!(
        log_r.usage.lock().unwrap()[0].final_state.as_deref(),
        Some("refusal")
    );

    t1.abort();
    t2.abort();
    tr1.abort();
    tr2.abort();
}

pub(super) async fn failover_task_drop_and_client_disconnect_trigger_raii_lease_release() {
    use tokio::io::AsyncWriteExt;

    // Server A: accepts connection and hangs BEFORE writing response headers.
    let listener_hang = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_hang = listener_hang.local_addr().unwrap();
    let t_hang = tokio::spawn(async move {
        while let Ok((sock, _)) = listener_hang.accept().await {
            tokio::spawn(async move {
                let _keep = sock;
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
        }
    });

    let engine = engine_with_api_endpoints(&["ep1"]);
    let mut fleet = MockFleetStore::default();
    fleet.endpoints.insert(
        "ep1".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: format!("http://{addr_hang}"),
            api_key: "sk-test".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    let log_sink = Arc::new(MockLogSink::default());
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        log_sink.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    ));

    // 1. Pre-header task abort -> LeaseGuard::drop guarantees 0 ghost leases.
    let r_clone = Arc::clone(&runner);
    let task = tokio::spawn(async move {
        let _ = r_clone
            .execute_unified(sample_unified_stream_ctx(
                "req-abort-1",
                "claude-sonnet-4-6",
            ))
            .await;
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while engine.health().active_leases == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(engine.health().active_leases, 1);

    task.abort();
    let _ = task.await;
    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(engine.health().active_leases, 0);
    assert!(log_sink.inflight.lock().unwrap().is_empty());

    // 2. Post-commit client disconnect (dropping body_rx while upstream hangs) -> 0 ghost leases.
    let listener_slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_slow = listener_slow.local_addr().unwrap();
    let t_slow = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener_slow.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let chunk = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_disc\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                    chunk.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(chunk).await;
                let _ = sock.write_all(b"\r\n").await;
                let _ = sock.flush().await;
                // Hold stream open indefinitely after first chunk!
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
        }
    });

    let engine2 = engine_with_api_endpoints(&["ep1"]);
    let mut fleet2 = MockFleetStore::default();
    fleet2.endpoints.insert(
        "ep1".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: format!("http://{addr_slow}"),
            api_key: "sk-test".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    let log_sink2 = Arc::new(MockLogSink::default());
    let fleet2_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet2);
    let runner2 = FailoverRunner::new(
        Arc::clone(&engine2),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet2_arc),
        log_sink2.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet2_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let out = runner2
        .execute_unified(sample_unified_stream_ctx(
            "req-disconnect-1",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("should receive committed response");
    let UnifiedExecutionOutcome::Stream(mut resp) = out else {
        panic!("expected Stream outcome, got {out:?}");
    };
    let first = resp.body_rx.recv().await.expect("first chunk");
    assert!(String::from_utf8_lossy(&first).contains("message_start"));
    assert_eq!(engine2.health().active_leases, 1);

    // Simulate client disconnect by dropping body_rx.
    drop(resp);

    wait_until_zero_leases(&engine2, 1000).await;
    assert_eq!(engine2.health().active_leases, 0);
    assert!(log_sink2.inflight.lock().unwrap().is_empty());
    assert_eq!(
        log_sink2.usage.lock().unwrap()[0].final_state.as_deref(),
        Some("cancelled")
    );

    t_hang.abort();
    t_slow.abort();
}

pub(super) async fn failover_pre_dispatch_block_short_circuits_before_acquire() {
    let engine = engine_with_api_endpoints(&["ep1"]);
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(MockFleetStore::default());
    let log_sink = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        log_sink.clone(),
        Arc::new(BlockingGate {
            status: 403,
            code: "hard_policy_blocked",
            message: "request blocked by risk gate",
        }),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let out = runner
        .execute_unified(sample_unified_stream_ctx(
            "req-block-1",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("pre-dispatch block renders immediate 403 response");
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected Immediate 403 block, got {out:?}");
    };
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    assert!(
        String::from_utf8_lossy(&resp.body).contains("hard_policy_blocked"),
        "expected hard_policy_blocked in response body: {}",
        String::from_utf8_lossy(&resp.body)
    );
    assert_eq!(engine.health().active_leases, 0);
    let usage = log_sink.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status, Some(403));
    assert_eq!(usage[0].error_code.as_deref(), Some("hard_policy_blocked"));
    assert_eq!(usage[0].final_state.as_deref(), Some("rejected"));
}

pub(super) fn pricing_calculates_usd_rate_multiplier_long_context_and_sync_flush() {
    use gateway_proto::CacheTtl;
    use gateway_store::WindowQuotaState;

    // 1. claude-sonnet-4-6: input=$3/M, output=$15/M, cache_read=$0.30/M, cache_5m=$3.75/M, cache_1h=$6/M
    let usage = AnthropicPricingInput {
        input_tokens: 1_000_000,
        output_tokens: 100_000,
        cache_read_tokens: 500_000,
        cache_creation_tokens: 200_000,
        cache_creation_5m_tokens: 100_000,
        cache_creation_1h_tokens: 100_000,
        cache_ttl: Some(CacheTtl::FiveMin),
        fast_mode: false,
    };
    let cost = calculate_anthropic_cost("claude-sonnet-4-6-20260514[1m]", &usage, 1.5);
    assert!(cost.known);
    assert_eq!(cost.pricing_model, Some("claude-sonnet-4-6"));
    assert_eq!(cost.price_source, Some(BUILTIN_PRICE_SOURCE));
    assert_eq!(cost.price_version, Some(BUILTIN_PRICE_VERSION));
    // 3.0 + 1.5 + 0.15 + 0.375 + 0.60 = 5.625
    assert!((cost.input_cost - 3.0).abs() < 1e-8);
    assert!((cost.output_cost - 1.5).abs() < 1e-8);
    assert!((cost.cache_read_cost - 0.15).abs() < 1e-8);
    assert!((cost.cache_creation_cost - 0.975).abs() < 1e-8);
    assert!((cost.total_cost - 5.625).abs() < 1e-8);
    assert!((cost.actual_cost - 8.4375).abs() < 1e-8);

    // 2. claude-opus-5-5 fast mode: input=$8/M, output=$40/M
    let fast_usage = AnthropicPricingInput {
        input_tokens: 100_000,
        output_tokens: 50_000,
        fast_mode: true,
        ..Default::default()
    };
    let fast_cost = calculate_anthropic_cost("claude-opus-5.5", &fast_usage, 1.0);
    assert!(fast_cost.known);
    assert_eq!(fast_cost.speed, "fast");
    assert!((fast_cost.total_cost - (0.8 + 2.0)).abs() < 1e-8);

    // 3. claude-haiku-5-5 >100k long context tier: input=$0.50/M, output=$2.50/M
    let long_usage = AnthropicPricingInput {
        input_tokens: 150_000,
        output_tokens: 10_000,
        ..Default::default()
    };
    let long_cost = calculate_anthropic_cost("claude-haiku-5-5", &long_usage, 1.0);
    assert!(long_cost.known);
    assert!(long_cost.long_context);
    assert!((long_cost.total_cost - (0.075 + 0.025)).abs() < 1e-8);

    // 4. force_sync_flush triggers on total quota hit and active window >= 95%, not on expired window
    let now_ms = 1_796_550_000_000u64;
    let mut key = sample_api_key();
    key.quota_limit = Some(10.0);
    key.quota_used = 9.5;
    assert!(!should_force_sync_flush(&key, 0.1, now_ms));
    assert!(should_force_sync_flush(&key, 0.5, now_ms));

    key.quota_limit = None;
    key.window_5h = WindowQuotaState {
        limit: Some(1.0),
        used: 0.94,
        window_start: Some(error::format_utc_rfc3339_ms(now_ms - 60_000)),
    };
    assert!(should_force_sync_flush(&key, 0.02, now_ms));

    // Expired 5h window (6h ago) resets to 0 so does not trigger sync flush.
    key.window_5h.window_start = Some(error::format_utc_rfc3339_ms(now_ms - 6 * 3_600_000));
    assert!(!should_force_sync_flush(&key, 0.02, now_ms));
}

pub(super) async fn failover_records_nonzero_usd_billing_and_force_sync_flush_on_quota_hit() {
    let hits = Arc::new(AtomicUsize::new(0));
    let (url1, t1) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        vec![
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":1000,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":1000}}}\n\n",
            b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":500}}\n\n",
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ],
        Arc::clone(&hits),
    )
    .await;

    let engine = engine_with_api_endpoints(&["ep1"]);
    let mut fleet = MockFleetStore::default();
    fleet.endpoints.insert(
        "ep1".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: url1,
            api_key: "sk-test".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    let auth_store = Arc::new(MockAuthStore::default());
    let log_sink = Arc::new(MockLogSink::default());
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        auth_store.clone(),
        Arc::clone(&fleet_arc),
        log_sink.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let mut ctx = sample_unified_stream_ctx("req-bill-1", "claude-sonnet-4-6");
    ctx.api_key.rate_multiplier = 2.0;
    ctx.api_key.quota_limit = Some(0.05);
    ctx.api_key.quota_used = 0.04;

    let out = runner
        .execute_unified(ctx)
        .await
        .expect("billing stream should succeed");
    let UnifiedExecutionOutcome::Stream(resp) = out else {
        panic!("expected Stream outcome, got {out:?}");
    };
    let _ = collect_rx_bytes(resp.body_rx).await;
    wait_until_zero_leases(&engine, 1000).await;

    // claude-sonnet-4-6: 1k in ($0.003) + 500 out ($0.0075) + 2k cache_read ($0.0006) + 1k unsplit cache write at the official 5m default ($0.00375) = $0.01485
    // rate_multiplier = 2.0 -> actual_cost = $0.0297; quota_used(0.04) + 0.0297 >= 0.05 -> force_sync_flush = true!
    let deltas = auth_store.deltas.lock().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].tokens_in, 1000);
    assert_eq!(deltas[0].tokens_out, 500);
    assert_eq!(deltas[0].cache_read, 2000);
    assert_eq!(deltas[0].cache_write, 1000);
    assert!((deltas[0].cost_usd - 0.0297).abs() < 1e-6);
    assert!(deltas[0].force_sync_flush);

    let usage_rows = log_sink.usage.lock().unwrap();
    assert_eq!(usage_rows.len(), 1);
    assert_eq!(
        usage_rows[0].pricing_model.as_deref(),
        Some("claude-sonnet-4-6")
    );
    assert_eq!(usage_rows[0].price_source.as_deref(), Some("builtin"));
    assert_eq!(
        usage_rows[0].price_version.as_deref(),
        Some(BUILTIN_PRICE_VERSION)
    );
    assert!((usage_rows[0].total_cost.unwrap() - 0.01485).abs() < 1e-6);
    assert!((usage_rows[0].actual_cost.unwrap() - 0.0297).abs() < 1e-6);
    assert!(usage_rows[0].input_cost.unwrap() > 0.0);
    assert!(usage_rows[0].output_cost.unwrap() > 0.0);
    assert!(usage_rows[0].cache_read_cost.unwrap() > 0.0);
    assert!(usage_rows[0].cache_creation_cost.unwrap() > 0.0);

    t1.abort();
}

pub(super) async fn failover_sticky_rejected_betas_atomic_strip_and_same_account_retry() {
    let sock_guard = unique_uds_path("sticky-rejected-beta");
    let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
    let seen_betas = Arc::new(Mutex::new(Vec::<String>::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let srv_betas = Arc::clone(&seen_betas);
    let srv_hits = Arc::clone(&hits);

    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let beta_store = Arc::clone(&srv_betas);
            let h = Arc::clone(&srv_hits);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let beta_store = Arc::clone(&beta_store);
                    let h = Arc::clone(&h);
                    async move {
                        let hit_no = h.fetch_add(1, Ordering::SeqCst) + 1;
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let env: serde_json::Value =
                            serde_json::from_slice(&bytes).unwrap_or_default();
                        let beta_hdr = env["headers"]["anthropic-beta"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        beta_store.lock().unwrap().push(beta_hdr);

                        let error = match hit_no {
                            1 => Some(
                                "Unexpected value(s) 'advanced-tool-use-2025-11-20' for the 'anthropic-beta' header.\nMissing required anthropic-beta header: inline-tools-2026-09-15, structured-outputs-2025-12-15",
                            ),
                            4 => Some(
                                "messages.3.content.1.tool_addition.tool: a `tool_definition` requires anthropic-beta: inline-tools-2026-09-15",
                            ),
                            6 => Some(
                                "tools.0.strict requires anthropic-beta: structured-outputs-2025-12-15, advanced-tool-use-2025-11-20 is invalid for the anthropic-beta header",
                            ),
                            _ => None,
                        };
                        if let Some(message) = error {
                            let err_body = Bytes::from(serde_json::json!({
                                "type": "error", "error": {"type": "invalid_request_error", "message": message}
                            }).to_string());
                            let frames = vec![Ok::<_, Infallible>(Frame::data(err_body))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        } else {
                            let ok_body = Bytes::from_static(
                                br#"{"id":"msg_beta_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":2}}"#,
                            );
                            let frames = vec![Ok::<_, Infallible>(Frame::data(ok_body))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        }
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let token_path = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet
        .tokens
        .insert(token_path.clone(), Arc::from("tok-beta-1"));
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("acc-beta-1")),
            dataplane: CompactString::const_new("crag"),
            kernel_socket: Some(sock_guard.0.clone()),
            worker_token_file: Some(token_path),
            ..Default::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let make_beta_req = |req_id: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("advanced-tool-use-2025-11-20,prompt-caching-2024-07-31"),
        );
        let raw = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":128,"tools":[{"name":"Read","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}],"messages":[{"role":"user","content":"hi"}]}"#,
        );
        sample_unified_ctx(req_id, raw, headers)
    };

    // 1. First request hits 400 rejecting `advanced-tool-use-2025-11-20` -> atomically strips
    //    it, records it in sticky cache, and retries on the SAME account to 200!
    let out1 = runner
        .execute_unified(make_beta_req("req-beta-1"))
        .await
        .expect("same-account rejected-beta retry should succeed");
    let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
        panic!("expected Immediate 200 after same-account beta retry, got {out1:?}");
    };
    assert_eq!(resp1.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        runner.sticky_rejected_betas_for("acc-beta-1"),
        ["advanced-tool-use-2025-11-20"]
    );

    // 2. Subsequent request reuses sticky cache and strips the rejected beta on attempt 1!
    let out2 = runner
        .execute_unified(make_beta_req("req-beta-2"))
        .await
        .expect("second request should succeed on first try with sticky cache");
    let UnifiedExecutionOutcome::Immediate(resp2) = out2 else {
        panic!("expected Immediate 200 on cached beta strip, got {out2:?}");
    };
    assert_eq!(resp2.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    // A missing requirement must reach the caller without a strip-and-retry on this account.
    let resume = |id: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert(
            "x-claude-code-session-id",
            HeaderValue::from_static("11111111-1111-4111-8111-111111111111"),
        );
        let body = serde_json::json!({
            "model": "claude-opus-5-5", "max_tokens": 128,
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "Previous conversation summary"},
                {"role": "assistant", "content": "Acknowledged"},
                {"role": "user", "content": "Check notes"},
                {"role": "system", "content": [
                    {"type": "text", "text": "A tool was added."},
                    {"type": "tool_addition", "tool": {"type": "tool_definition",
                        "definition": {"name": "lookup_note", "input_schema": {"type": "object"}}}}
                ]},
                {"role": "assistant", "content": "Ready"},
                {"role": "user", "content": "Continue"}
            ]
        });
        sample_unified_ctx(id, Bytes::from(body.to_string()), headers)
    };
    for (id, expected) in [
        ("req-beta-3", StatusCode::BAD_REQUEST),
        ("req-beta-4", StatusCode::OK),
    ] {
        let UnifiedExecutionOutcome::Immediate(resp) =
            runner.execute_unified(resume(id)).await.unwrap()
        else {
            panic!("expected immediate response");
        };
        assert_eq!(resp.status, expected);
        assert_eq!(
            runner.sticky_rejected_betas_for("acc-beta-1"),
            ["advanced-tool-use-2025-11-20"]
        );
    }
    let captured = seen_betas.lock().unwrap().clone();
    assert_eq!(captured.len(), 5);
    assert!(
        captured[3..]
            .iter()
            .all(|hdr| hdr.contains("inline-tools-2026-09-15"))
    );
    assert!(captured[0].contains("advanced-tool-use-2025-11-20"));
    assert!(!captured[1].contains("advanced-tool-use-2025-11-20"));
    assert!(!captured[2].contains("advanced-tool-use-2025-11-20"));
    assert_eq!(engine.health().active_leases, 0);

    // A rejection after a comma must survive removal of the preceding requirement.
    runner.clear_sticky_rejected_betas("acc-beta-1");
    let UnifiedExecutionOutcome::Immediate(resp) = runner
        .execute_unified(make_beta_req("req-beta-5"))
        .await
        .unwrap()
    else {
        panic!("expected immediate response after same-account retry");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(
        runner.sticky_rejected_betas_for("acc-beta-1"),
        ["advanced-tool-use-2025-11-20"]
    );
    let captured = seen_betas.lock().unwrap();
    assert_eq!(captured.len(), 7);
    assert!(captured[5].contains("advanced-tool-use-2025-11-20"));
    assert!(!captured[6].contains("advanced-tool-use-2025-11-20"));

    server_task.abort();
}

pub(super) fn failover_config_resolves_live_web_routing_overrides_and_clamps() {
    let base = FailoverConfig::default();
    let empty = base.resolve_with_routing(&serde_json::json!({}));
    assert_eq!(
        empty.max_accounts_per_request,
        base.max_accounts_per_request
    );
    assert_eq!(
        empty.max_same_account_retries,
        base.max_same_account_retries
    );
    assert_eq!(empty.stream_idle_timeout_ms, base.stream_idle_timeout_ms);

    let routing = serde_json::json!({
        "failover": {
            "max_accounts_per_request": 2,
            "max_account_switches": 1,
            "max_total_attempts": 7,
            "max_same_account_retries": 3,
            "same_account_retry_delay_ms": 250,
            "same_account_retry_max_hop_ms": 4000,
            "total_retry_deadline_ms": 45000,
            "stream_idle_timeout_ms": 240000,
            "delivery_mode": "verified"
        },
        "gemini": {
            "pool": {
                "first_byte_timeout_ms": 90000,
                "idle_timeout_ms": 150000
            },
            "failover": {
                "max_account_switches": 2
            }
        }
    });
    let eff = base.resolve_with_routing(&routing);
    assert_eq!(eff.max_accounts_per_request, 2);
    assert_eq!(eff.max_account_switches, 1);
    assert_eq!(eff.max_total_attempts, 7);
    assert_eq!(eff.max_same_account_retries, 3);
    assert_eq!(eff.same_account_retry_delay_ms, 250);
    assert_eq!(eff.same_account_retry_max_hop_ms, 4000);
    assert_eq!(eff.total_retry_deadline_ms, 45000);
    assert_eq!(eff.stream_idle_timeout_ms, 240_000);
    assert_eq!(eff.delivery_mode, SseMode::Verified);
    assert_eq!(eff.resolve_gemini_timeouts_ms(&routing), (90_000, 150_000));
    // Video turns double the resolved first-byte budget (180s baseline -> 360s), capped at
    // the 1h ceiling; non-video turns keep the configured budget byte-for-byte.
    assert_eq!(
        FailoverConfig::weight_gemini_first_byte_ms(180_000, false),
        180_000
    );
    assert_eq!(
        FailoverConfig::weight_gemini_first_byte_ms(180_000, true),
        360_000
    );
    assert_eq!(
        FailoverConfig::weight_gemini_first_byte_ms(STREAM_IDLE_TIMEOUT_MAX_MS, true),
        STREAM_IDLE_TIMEOUT_MAX_MS
    );
    assert_eq!(eff.resolve_gemini_max_switches(&routing), 2);
    // Without `gemini.pool.first_byte_timeout_ms`, Gemini waits the 180s pool default, not
    // the generic 600s `failover.first_byte_timeout_ms`.
    assert_eq!(
        base.resolve_gemini_timeouts_ms(&serde_json::json!({})).0,
        crate::GEMINI_DEFAULT_FIRST_BYTE_TIMEOUT_MS
    );
    assert_eq!(crate::GEMINI_DEFAULT_FIRST_BYTE_TIMEOUT_MS, 180_000);

    // Out-of-range clamps match Node `config.mjs` & `gemini/routing-config.mjs`.
    let clamped = base.resolve_with_routing(&serde_json::json!({
        "failover": {
            "max_accounts_per_request": 99,
            "stream_idle_timeout_ms": 5000
        }
    }));
    assert_eq!(
        clamped.max_accounts_per_request,
        MAX_ACCOUNTS_PER_REQUEST_CAP
    );
    assert_eq!(clamped.stream_idle_timeout_ms, STREAM_IDLE_TIMEOUT_MIN_MS);

    let clamped_hi = base.resolve_with_routing(&serde_json::json!({
        "failover": {
            "stream_idle_timeout_ms": 9_999_999
        }
    }));
    assert_eq!(
        clamped_hi.stream_idle_timeout_ms,
        STREAM_IDLE_TIMEOUT_MAX_MS
    );
}

pub(super) async fn failover_anthropic_api_endpoint_sub_key_failover_without_switching_endpoint() {
    for veto in [false, true] {
        anthropic_sub_key_auth_error(veto).await;
    }
}

async fn anthropic_sub_key_auth_error(veto: bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let srv_hits = Arc::clone(&hits);
    let srv = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            srv_hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req_str = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if idx == 0 {
                assert!(req_str.contains("x-api-key: sk-bad"));
                let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
                let header = if veto {
                    "x-should-failover: false\r\n"
                } else {
                    ""
                };
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            } else {
                assert!(req_str.contains("x-api-key: sk-good"));
                let body = r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"subkey-ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        }
    });

    let engine = engine_with_api_endpoints(&["ep1"]);
    let mut fleet = MockFleetStore::default();
    fleet.endpoints.insert(
        "ep1".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: format!("http://{addr}"),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            api_key_entries: vec![
                gateway_store::ApiEndpointKeyRecord {
                    id: CompactString::const_new("k1"),
                    api_key: "sk-bad".to_owned(),
                    ..Default::default()
                },
                gateway_store::ApiEndpointKeyRecord {
                    id: CompactString::const_new("k2"),
                    api_key: "sk-good".to_owned(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let api_client = Arc::new(ApiDirectClient::default());
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::clone(&api_client),
        FailoverConfig::default(),
    );

    let raw_nonstream = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":128,"messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-1"}}"#,
    );
    let out = runner
        .execute_unified(sample_unified_ctx(
            "req-subkey-1",
            raw_nonstream,
            HeaderMap::new(),
        ))
        .await
        .expect("expected an upstream response");
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected non-streaming response, got {out:?}");
    };
    if veto {
        srv.abort();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!resp.status.is_success());
        return;
    }
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(String::from_utf8_lossy(&resp.body).contains("subkey-ok"));
    assert!(api_client.sub_key_cooldown_until("k1").is_some());
    srv.await.unwrap();
}

/// The only key's proxy was deleted: a clear error, no upstream request, no penalty. With a second
/// channel in the pool the request moves on, also for a session that lives on the broken one.
pub(super) async fn api_endpoint_with_no_usable_key_proxy_sends_nothing_and_is_not_penalized() {
    let ok_body: &[u8] = br#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#;
    let hits = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
    let mut urls = Vec::new();
    let mut servers = Vec::new();
    for h in &hits {
        let (url, task) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "application/json")],
            vec![ok_body],
            Arc::clone(h),
        )
        .await;
        urls.push(url);
        servers.push(task);
    }
    let endpoint = |idx: usize, gone: bool| {
        Arc::new(ApiEndpointRecord {
            id: CompactString::from(format!("ep{}", idx + 1)),
            node_key: CompactString::from(format!("api_endpoint:ep{}", idx + 1)),
            base_url: urls[idx].clone(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            api_key_entries: vec![gateway_store::ApiEndpointKeyRecord {
                id: CompactString::from(format!("k{}", idx + 1)),
                api_key: "sk-test".to_owned(),
                proxy_unavailable: gone.then_some(gateway_store::ProxyUnavailable::Deleted),
                ..Default::default()
            }],
            ..Default::default()
        })
    };
    let run = async |req: &str, engine: &Arc<SchedulerEngine>, eps: Vec<Arc<ApiEndpointRecord>>| {
        let mut fleet = MockFleetStore {
            routing_raw: serde_json::json!({ "failover": { "keep_session_home": true } }),
            ..Default::default()
        };
        for ep in eps {
            fleet.endpoints.insert(ep.id.to_string(), ep);
        }
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let client = Arc::new(ApiDirectClient::default());
        let runner = FailoverRunner::with_config(
            Arc::clone(engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::clone(&client),
            FailoverConfig::default(),
        );
        let raw = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":16,"messages":[{"role":"user","content":"one"},{"role":"assistant","content":"two"},{"role":"user","content":"three"}],"metadata":{"user_id":"550e8400-e29b-41d4-a716-446655440999"}}"#,
        );
        let headers = HeaderMap::from_iter([(
            http::HeaderName::from_static("x-session-id"),
            HeaderValue::from_static("550e8400-e29b-41d4-a716-446655440999"),
        )]);
        let out = runner
            .execute_unified(sample_unified_ctx(req, raw, headers))
            .await
            .expect("an answer, not a scheduling error");
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate, got {out:?}");
        };
        assert!(client.sub_key_cooldown_until("k1").is_none());
        resp
    };

    let engine = engine_with_api_endpoints(&["ep1"]);
    let resp = run("req-only", &engine, vec![endpoint(0, true)]).await;
    let body = String::from_utf8_lossy(&resp.body).into_owned();
    assert_eq!(resp.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("api_key_proxy_unavailable"), "{body}");
    assert!(body.contains("代理已删除"), "{body}");
    assert_eq!(hits[0].load(Ordering::SeqCst), 0);
    let live = engine.live_snapshot();
    assert_eq!(live.nodes[0].node_cooldown_until_ms, 0);
    assert!(!live.nodes[0].restricted);
    assert_eq!(live.nodes[0].sink_seq, 0);

    // ep1 is preferred and holds the session after the first request.
    let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
    let resp = run(
        "req-home",
        &engine,
        vec![endpoint(0, false), endpoint(1, false)],
    )
    .await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(hits[0].load(Ordering::SeqCst), 1);
    let resp = run(
        "req-moved",
        &engine,
        vec![endpoint(0, true), endpoint(1, false)],
    )
    .await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(hits[0].load(Ordering::SeqCst), 1);
    assert_eq!(hits[1].load(Ordering::SeqCst), 1);
    for s in servers {
        s.abort();
    }
}
