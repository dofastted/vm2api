use super::*;

#[tokio::test]
async fn crag_uds_streaming_and_pool_reuse() {
    let sock_guard = unique_uds_path("stream");
    let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
    let hits = Arc::new(AtomicUsize::new(0));
    let seen_token = Arc::new(Mutex::new(String::new()));
    let seen_body = Arc::new(Mutex::new(String::new()));

    let srv_hits = Arc::clone(&hits);
    let srv_tok = Arc::clone(&seen_token);
    let srv_body = Arc::clone(&seen_body);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&srv_hits);
            let tok = Arc::clone(&srv_tok);
            let body_store = Arc::clone(&srv_body);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    let tok = Arc::clone(&tok);
                    let body_store = Arc::clone(&body_store);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if let Some(v) = req.headers().get(HEADER_KIN_INTERNAL_TOKEN) {
                            *tok.lock().unwrap() = v.to_str().unwrap_or("").to_owned();
                        }
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        *body_store.lock().unwrap() = String::from_utf8_lossy(&bytes).into_owned();

                        let chunks = vec![
                            Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
                            ))),
                            Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"event: content_block_delta\ndata: {\"delta\":{\"text\":\"hi\"}}\n\n",
                            ))),
                        ];
                        let body = StreamBody::new(futures_util::stream::iter(chunks));
                        let resp = Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .header("anthropic-ratelimit-unified-5h-utilization", "0.42")
                            .body(body)
                            .unwrap();
                        Ok::<_, Infallible>(resp)
                    }
                });
                let _ = hyper_http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let token_path = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet
        .tokens
        .insert(token_path.clone(), Arc::from("secret-uds-token-123"));
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm1"),
        node_key: CompactString::const_new("claude_vm:vm1"),
        kernel_socket: Some(sock_guard.0.clone()),
        worker_token_file: Some(token_path),
        ..Default::default()
    };
    let client = CragUdsClient::new(
        PathBuf::from("/virtual"),
        Arc::new(fleet),
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
    );

    let raw_body = Bytes::from_static(br#"{"model":"claude-sonnet-4-6","stream":true}"#);
    let dispatch_req = CragDispatchRequest {
        request_id: CompactString::const_new("req-uds-1"),
        gateway_request_id: Some(CompactString::const_new("gw-1")),
        tenant_id: Some(CompactString::const_new("user_1")),
        request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
        stream: true,
        delivery_mode: SseMode::Realtime,
        headers: BTreeMap::new(),
        raw_body_bytes: raw_body,
        fallback_body_json: None,
        queue_wait_ms: 0,
        first_byte_timeout_ms: 5_000,
        stream_idle_timeout_ms: 5_000,
        native_handoff_v1: false,
        provider_result_v2: true,
        cache_ttl: None,
        preserve_cache_breakpoints: None,
        virtual_cwd: None,
        caller_cwd: None,
        first_user_prefix: None,
        slot_switched: None,
        is_tool_continuation: None,
        builtin_task_kind: None,
        compaction_trigger: None,
        now_sec: Some(1_770_000_000),
    };

    let mut resp = client
        .dispatch_messages(&vm, &dispatch_req)
        .await
        .expect("uds dispatch should succeed");
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(
        resp.headers
            .get("anthropic-ratelimit-unified-5h-utilization")
            .unwrap(),
        "0.42"
    );

    let mut received = Vec::new();
    while let Some(chunk) = resp.body.next_chunk().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    let text = String::from_utf8(received).unwrap();
    assert!(text.contains("message_start"));
    assert!(text.contains("\"text\":\"hi\""));
    assert_eq!(seen_token.lock().unwrap().as_str(), "secret-uds-token-123");

    let env_json: serde_json::Value =
        serde_json::from_str(&seen_body.lock().unwrap()).expect("valid envelope json");
    assert_eq!(env_json["request_id"], "req-uds-1");
    assert_eq!(env_json["delivery_mode"], "realtime");
    assert_eq!(env_json["gateway_policy"]["provider_result_v2"], true);
    assert_eq!(env_json["body"]["model"], "claude-sonnet-4-6");

    // Clean EOF returns persistent connection to UDS pool.
    assert_eq!(client.pooled_idle_connections(&sock_guard.0), 1);

    // Second request reuses the pooled connection cleanly.
    let mut resp2 = client
        .dispatch_messages(&vm, &dispatch_req)
        .await
        .expect("second uds dispatch should succeed");
    let _ = resp2.body.collect_bounded(65536).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(client.pooled_idle_connections(&sock_guard.0), 1);

    server_task.abort();
}

#[tokio::test]
async fn crag_uds_license_denied_is_fail_closed() {
    let sock_guard = unique_uds_path("license-deny");
    let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
    let hits = Arc::new(AtomicUsize::new(0));
    let srv_hits = Arc::clone(&hits);
    let server_task = tokio::spawn(async move {
        while let Ok((_stream, _)) = listener.accept().await {
            srv_hits.fetch_add(1, Ordering::SeqCst);
        }
    });

    let token_path = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(token_path.clone(), Arc::from("tok"));
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm1"),
        node_key: CompactString::const_new("claude_vm:vm1"),
        kernel_socket: Some(sock_guard.0.clone()),
        worker_token_file: Some(token_path),
        ..Default::default()
    };
    let client = CragUdsClient::new(
        PathBuf::from("/virtual"),
        Arc::new(fleet),
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Denied {
            code: CompactString::const_new("license_expired"),
            status: 403,
            message: "CRAG slot license expired".to_owned(),
        })),
    );

    let req = CragDispatchRequest {
        request_id: CompactString::const_new("req-deny-1"),
        gateway_request_id: None,
        tenant_id: None,
        request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
        stream: true,
        delivery_mode: SseMode::Realtime,
        headers: BTreeMap::new(),
        raw_body_bytes: Bytes::from_static(br#"{"model":"claude-sonnet-4-6"}"#),
        fallback_body_json: None,
        queue_wait_ms: 0,
        first_byte_timeout_ms: 2_000,
        stream_idle_timeout_ms: 2_000,
        native_handoff_v1: false,
        provider_result_v2: false,
        cache_ttl: None,
        preserve_cache_breakpoints: None,
        virtual_cwd: None,
        caller_cwd: None,
        first_user_prefix: None,
        slot_switched: None,
        is_tool_continuation: None,
        builtin_task_kind: None,
        compaction_trigger: None,
        now_sec: Some(1_770_000_000),
    };

    let err = client
        .dispatch_messages(&vm, &req)
        .await
        .err()
        .expect("denied license must fail-closed");
    match err {
        GatewayError::Blocked {
            http_status, code, ..
        } => {
            assert_eq!(http_status, 403);
            assert_eq!(code.as_str(), "license_expired");
        }
        other => panic!("expected GatewayError::Blocked, got {other:?}"),
    }
    // Fail-closed: socket was NEVER even dialed!
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    server_task.abort();
}

#[tokio::test]
async fn api_direct_streaming_proxy_pool_reuse_and_dataplane_quota_writeback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_headers = Arc::new(Mutex::new(HeaderMap::new()));
    let seen_raw_body = Arc::new(Mutex::new(Bytes::new()));

    let srv_hdrs = Arc::clone(&seen_headers);
    let srv_body = Arc::clone(&seen_raw_body);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hdrs = Arc::clone(&srv_hdrs);
            let body_store = Arc::clone(&srv_body);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hdrs = Arc::clone(&hdrs);
                    let body_store = Arc::clone(&body_store);
                    async move {
                        *hdrs.lock().unwrap() = req.headers().clone();
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        *body_store.lock().unwrap() = bytes;

                        let chunks = vec![
                            Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"data: {\"type\":\"message_start\"}\n\n",
                            ))),
                            Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"data: {\"type\":\"message_stop\"}\n\n",
                            ))),
                        ];
                        let resp = Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .header("anthropic-ratelimit-unified-5h-utilization", "0.84")
                            .header("anthropic-ratelimit-unified-7d-utilization", "0.31")
                            .body(StreamBody::new(futures_util::stream::iter(chunks)))
                            .unwrap();
                        Ok::<_, Infallible>(resp)
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let client = ApiDirectClient::default();

    // Verify proxy + TLS mode pool key normalization and reuse.
    let _c1 = client.client_for_proxy(None).unwrap();
    let _c2 = client.client_for_proxy(Some("")).unwrap();
    let _c3 = client.client_for_proxy(Some("direct")).unwrap();
    assert_eq!(client.cached_pool_len(), 1);
    let _c4 = client
        .client_for_proxy(Some("socks5h://127.0.0.1:10808"))
        .unwrap();
    assert_eq!(client.cached_pool_len(), 2);
    let _c5 = client
        .client_for_proxy_with_tls(None, UpstreamTlsMode::InsecureSkipVerify)
        .unwrap();
    assert_eq!(client.cached_pool_len(), 3);

    let mut ep_headers = BTreeMap::new();
    ep_headers.insert(
        "anthropic-beta".to_owned(),
        "interleaved-thinking-2025-05-14".to_owned(),
    );
    let endpoint = ApiEndpointRecord {
        id: CompactString::const_new("ep1"),
        node_key: CompactString::const_new("api_endpoint:ep1"),
        base_url: format!("http://{addr}"),
        api_key: "sk-ant-upstream-key".to_owned(),
        protocol: CompactString::const_new("anthropic"),
        proxy_url: None,
        headers: ep_headers,
        body_policy: None,
        model_map: BTreeMap::new(),
        enabled: true,
        ..Default::default()
    };

    let mut builder_headers = HeaderMap::new();
    builder_headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("interleaved-thinking-2025-05-14,prompt-caching-2024-07-31"),
    );
    builder_headers.insert("x-app", HeaderValue::from_static("claude-code"));

    let raw_body = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":true,"messages":[{"role":"user","content":"ping"}]}"#,
    );
    let mut resp = client
        .dispatch_typed_http(
            &endpoint,
            "/v1/messages?beta=true",
            "claude-sonnet-4-6".to_owned(),
            raw_body.clone(),
            builder_headers,
            UpstreamTlsMode::Default,
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await
        .expect("api-direct typed HTTP dispatch should succeed");

    assert_eq!(resp.status, StatusCode::OK);
    let streamed = resp.body.collect_bounded(65536).await.unwrap();
    assert!(String::from_utf8_lossy(&streamed).contains("message_stop"));

    // Exact raw bytes forwarded without double JSON.stringify!
    assert_eq!(*seen_raw_body.lock().unwrap(), raw_body);

    // Endpoint auth + builder headers verified.
    let hdrs = seen_headers.lock().unwrap().clone();
    assert_eq!(hdrs.get("x-api-key").unwrap(), "sk-ant-upstream-key");
    assert!(hdrs.get(http::header::AUTHORIZATION).is_none());
    assert_eq!(hdrs.get("x-app").unwrap(), "claude-code");
    let beta = hdrs.get("anthropic-beta").unwrap().to_str().unwrap();
    assert!(beta.contains("interleaved-thinking-2025-05-14"));

    // Apply passive quota headers to SchedulerEngine under TelemetrySource::DataPlane.
    let engine = engine_with_api_endpoints(&["ep1"]);
    let upd = apply_upstream_response_telemetry(
        &engine,
        CompactString::const_new("api_endpoint:ep1"),
        resp.status,
        &resp.headers,
        None,
    )
    .expect("should apply quota headers");
    assert_eq!(upd.updated, 1);

    let live = engine.live_snapshot();
    let ep1 = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "api_endpoint:ep1")
        .unwrap();
    assert!((ep1.quota_util_5h_pct - 84.0).abs() < 0.01);
    assert!((ep1.quota_util_7d_pct - 31.0).abs() < 0.01);

    server_task.abort();
}

#[tokio::test]
async fn crag_uds_stream_idle_timeout_drops_connection() {
    use tokio::io::AsyncWriteExt;

    let sock_guard = unique_uds_path("idle-timeout");
    let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
    let server_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                let chunk = b"data: {\"type\":\"message_start\"}\n\n";
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                    chunk.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(chunk).await;
                let _ = stream.write_all(b"\r\n").await;
                let _ = stream.flush().await;
                // Hang after first chunk to trigger stream_idle_timeout_ms.
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
        }
    });

    let token_path = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(token_path.clone(), Arc::from("tok-1"));
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm1"),
        node_key: CompactString::const_new("claude_vm:vm1"),
        kernel_socket: Some(sock_guard.0.clone()),
        worker_token_file: Some(token_path),
        ..Default::default()
    };
    let client = CragUdsClient::new(
        PathBuf::from("/virtual"),
        Arc::new(fleet),
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
    );
    let req = CragDispatchRequest {
        request_id: CompactString::const_new("req-idle-1"),
        gateway_request_id: None,
        tenant_id: None,
        request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
        stream: true,
        delivery_mode: SseMode::Realtime,
        headers: BTreeMap::new(),
        raw_body_bytes: Bytes::from_static(br#"{"model":"claude-sonnet-4-6","stream":true}"#),
        fallback_body_json: None,
        queue_wait_ms: 0,
        first_byte_timeout_ms: 2_000,
        stream_idle_timeout_ms: 60,
        native_handoff_v1: false,
        provider_result_v2: false,
        cache_ttl: None,
        preserve_cache_breakpoints: None,
        virtual_cwd: None,
        caller_cwd: None,
        first_user_prefix: None,
        slot_switched: None,
        is_tool_continuation: None,
        builtin_task_kind: None,
        compaction_trigger: None,
        now_sec: Some(1_770_000_000),
    };

    let mut resp = client
        .dispatch_messages(&vm, &req)
        .await
        .expect("initial headers should succeed");
    let first = resp.body.next_chunk().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("message_start"));

    let second_err = resp
        .body
        .next_chunk()
        .await
        .expect("should yield error")
        .unwrap_err();
    assert_eq!(second_err.kind, UpstreamTransportKind::IdleTimeout);
    // Dirty timed-out connection must NOT be returned to UDS pool.
    assert_eq!(client.pooled_idle_connections(&sock_guard.0), 0);

    server_task.abort();
}

#[tokio::test]
async fn failover_crag_uds_end_to_end_and_license_fail_closed() {
    let sock_guard = unique_uds_path("failover-crag");
    let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
    let hits = Arc::new(AtomicUsize::new(0));
    let srv_hits = Arc::clone(&hits);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&srv_hits);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let _ = req.into_body().collect().await;
                        let chunks = vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_crag\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                        )))];
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("anthropic-ratelimit-unified-5h-utilization", "0.55")
                                .body(StreamBody::new(futures_util::stream::iter(chunks)))
                                .unwrap(),
                        )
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
        .insert(token_path.clone(), Arc::from("tok-vm1"));
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("acc-1")),
            kernel_socket: Some(sock_guard.0.clone()),
            worker_token_file: Some(token_path),
            ..Default::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

    // 1. Valid license -> routes to CRAG UDS, streams SSE, updates DataPlane quota, 0 ghost leases.
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let auth_store = Arc::new(MockAuthStore::default());
    let log_sink = Arc::new(MockLogSink::default());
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
    let out = runner
        .execute_unified(sample_unified_stream_ctx(
            "req-crag-ok-1",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("crag failover should succeed");
    let UnifiedExecutionOutcome::Stream(resp) = out else {
        panic!("expected Stream outcome, got {out:?}");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.selected_node.as_deref(), Some("claude_vm:vm1"));
    let body = collect_rx_bytes(resp.body_rx).await;
    assert!(String::from_utf8_lossy(&body).contains("message_stop"));
    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let vm1_live = engine
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    assert!((vm1_live.quota_util_5h_pct - 55.0).abs() < 0.01);

    // 2. Denied license -> fail-closed 403/503, 0 additional UDS hits, 0 ghost leases.
    let runner_denied = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Denied {
                code: CompactString::const_new("license_invalid"),
                status: 403,
                message: "bad license".to_owned(),
            })),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let denied_out = runner_denied
        .execute_unified(sample_unified_stream_ctx(
            "req-crag-deny-1",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("denied license renders fail-closed error response");
    let UnifiedExecutionOutcome::Immediate(denied_resp) = denied_out else {
        panic!("expected Immediate fail-closed response, got {denied_out:?}");
    };
    assert!(
        matches!(denied_resp.status.as_u16(), 403 | 503),
        "expected fail-closed 403/503, got {}",
        denied_resp.status
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(engine.health().active_leases, 0);

    server_task.abort();
}

#[tokio::test]
async fn crag_uds_reload_spec_over_real_unix_socket_enforces_token_and_wire_contract() {
    let sock_guard = unique_uds_path("spec-reload");
    let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
    let seen_requests = Arc::new(Mutex::new(Vec::<(String, String, serde_json::Value)>::new()));
    let srv_seen = Arc::clone(&seen_requests);

    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let store = Arc::clone(&srv_seen);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc =
                    service_fn(move |req: Request<Incoming>| {
                        let store = Arc::clone(&store);
                        async move {
                            let path = req.uri().path().to_owned();
                            let token = req
                                .headers()
                                .get(HEADER_KIN_INTERNAL_TOKEN)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let body_json: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap_or_default();
                            store.lock().unwrap().push((
                                path.clone(),
                                token.clone(),
                                body_json.clone(),
                            ));
                            if token != "secret-reload-token" {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::UNAUTHORIZED)
                                        .body(StreamBody::new(futures_util::stream::iter(vec![
                                            Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                                br#"{"error":"unauthorized"}"#,
                                            ))),
                                        ])))
                                        .unwrap(),
                                );
                            }
                            let source = body_json
                                .get("path")
                                .and_then(|v| v.as_str())
                                .map(|p| format!("file:{p}"))
                                .unwrap_or_else(|| "embedded".to_owned());
                            let resp_bytes = serde_json::to_vec(&serde_json::json!({
                                "ok": true,
                                "reloaded": true,
                                "protocol_spec_version": "2.1.337",
                                "protocol_spec_sha256": "abc123",
                                "spec_revision": "2026-12-06.99",
                                "source": source,
                            }))
                            .unwrap();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::iter(vec![Ok::<
                                        _,
                                        Infallible,
                                    >(
                                        Frame::data(Bytes::from(resp_bytes)),
                                    )])))
                                    .unwrap(),
                            )
                        }
                    });
                let _ = hyper_http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let token_path = PathBuf::from("/virtual/vm-rel/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet
        .tokens
        .insert(token_path.clone(), Arc::from("secret-reload-token"));
    fleet.vms.insert(
        "vm-rel".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-rel"),
            node_key: CompactString::const_new("claude_vm:vm-rel"),
            dataplane: CompactString::const_new("crag"),
            kernel_socket: Some(sock_guard.0.clone()),
            worker_token_file: Some(token_path),
            ..Default::default()
        }),
    );
    let client = CragUdsClient::new(
        PathBuf::from("/virtual"),
        Arc::new(fleet),
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
    );

    let override_p = Path::new("/opt/vm2api/data/claude-code-spec.override.json");
    let res1 = client
        .reload_spec("vm-rel", Some(override_p))
        .await
        .expect("reload_spec with explicit path must succeed");
    assert!(res1.ok);
    assert!(res1.reloaded);
    assert_eq!(res1.protocol_spec_version, "2.1.337");
    assert_eq!(res1.spec_revision, "2026-12-06.99");
    assert_eq!(
        res1.source,
        "file:/opt/vm2api/data/claude-code-spec.override.json"
    );

    let res2 = client
        .reload_spec("vm-rel", None)
        .await
        .expect("reload_spec without path must succeed");
    assert_eq!(res2.source, "embedded");

    // Reject parent directory traversal fail-closed before touching socket.
    let bad = client
        .reload_spec("vm-rel", Some(Path::new("/etc/../etc/passwd")))
        .await;
    assert!(bad.is_err());

    let recorded = seen_requests.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].0, DEFAULT_CRAG_SPEC_RELOAD_PATH);
    assert_eq!(recorded[0].1, "secret-reload-token");
    assert_eq!(
        recorded[0].2["path"],
        "/opt/vm2api/data/claude-code-spec.override.json"
    );
    assert_eq!(recorded[1].2, serde_json::json!({}));

    server_task.abort();
}

#[test]
fn crag_uds_resolves_nested_runtime_socket_and_internal_token_fallback() {
    let tmp = std::env::temp_dir().join(format!(
        "gateway-upstream-crag-uds-nested-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let custom_run = tmp.join("run-root").join("vm-crag-1");
    std::fs::create_dir_all(&custom_run).unwrap();
    std::fs::create_dir_all(tmp.join("vms").join("vm-crag-1").join("worker")).unwrap();
    std::fs::write(
        tmp.join("vms")
            .join("vm-crag-1")
            .join("worker")
            .join("config.json"),
        r#"{"legacy":true}"#,
    )
    .unwrap();

    let expected_sock = custom_run.join("kernel.sock");
    let expected_tok = custom_run.join("internal.token");
    let raw = serde_json::json!({
        "id": "vm-crag-1",
        "status": "running",
        "runtime": {
            "type": "docker",
            "kernel_socket": expected_sock.to_string_lossy()
        }
    });
    let vm = gateway_store::parse_vm_runtime_record(&tmp, &raw, &serde_json::json!({}))
        .expect("parsed vm");
    assert_eq!(vm.worker_token_file, None);

    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(MockFleetStore::default());
    let client = CragUdsClient::new(
        tmp.clone(),
        fleet,
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
    );
    let sock = client.resolve_socket_path(&vm);
    assert_eq!(sock, expected_sock);
    assert_eq!(client.resolve_token_path(&vm, &sock), expected_tok);

    let _ = std::fs::remove_dir_all(&tmp);
}
