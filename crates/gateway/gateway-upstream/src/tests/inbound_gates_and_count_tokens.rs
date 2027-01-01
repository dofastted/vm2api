use super::*;

async fn run_inbound_gate(
    request_id: &'static str,
    headers: HeaderMap,
    raw_body: &'static [u8],
    status: StatusCode,
    log_mode: &'static str,
) -> (serde_json::Value, Arc<MockLogSink>) {
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": {
                "claude_code_only": true,
                "blocked_clients": { "openclaw": true }
            },
            "logging": { "mode": log_mode }
        }),
        ..MockFleetStore::default()
    });
    let log_sink = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        sample_engine_with_claude_vm(),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        log_sink.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new(request_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from_static(raw_body),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("k_managed"),
                role: CompactString::const_new("user"),
                rate_multiplier: 1.0,
                ..ApiKeyAuthRecord::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(rendered) = outcome else {
        panic!("expected immediate response from inbound gate");
    };
    assert_eq!(rendered.status, status);
    let body = serde_json::from_slice(&rendered.body).unwrap();
    (body, log_sink)
}

async fn assert_inbound_gate_log(
    request_id: &'static str,
    headers: HeaderMap,
    raw_body: &'static [u8],
    status: StatusCode,
) -> (UsageLogRow, serde_json::Value) {
    let (body, log_sink) = run_inbound_gate(request_id, headers, raw_body, status, "debug").await;
    let usage_rows = log_sink.usage.lock().unwrap();
    assert_eq!(usage_rows.len(), 1, "missing usage row for {request_id}");
    let usage = &usage_rows[0];
    assert_eq!(usage.request_id, request_id);
    assert_eq!(usage.status, Some(i32::from(status.as_u16())));
    assert!(log_sink.attempts.lock().unwrap().is_empty());
    let debug_rows = log_sink.debug.lock().unwrap();
    assert_eq!(debug_rows.len(), 1);
    assert_eq!(debug_rows[0].request_id, request_id);
    let debug: serde_json::Value = serde_json::from_str(&debug_rows[0].record_json).unwrap();
    assert_eq!(debug["inbound_body"]["model"], "claude-haiku-4-5");
    assert_eq!(debug["response"]["status"], status.as_u16());
    (usage.clone(), body)
}

#[tokio::test]
async fn claude_native_fidelity_relay_headers_alone_do_not_grant_admission() {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("user-agent", "synthetic-relay/1"),
        ("x-app", "cli"),
        ("x-stainless-lang", "js"),
        ("anthropic-beta", "claude-code-20250219"),
        (
            "x-claude-code-session-id",
            "11111111-1111-4111-8111-111111111111",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    let (_, body) = assert_inbound_gate_log(
        "relay-unverified",
        headers,
        br#"{"model":"claude-haiku-4-5","max_tokens":128,"messages":[{"role":"user","content":"test"}]}"#,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(body["error"]["code"], "claude_code_only");
}

pub(super) async fn inbound_gate_log_claude_code_only_rejection() {
    let (usage, body) = assert_inbound_gate_log(
        "req_cco",
        HeaderMap::new(),
        br#"{"model":"claude-haiku-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(body["error"]["code"], "claude_code_only");
    assert_eq!(usage.final_state.as_deref(), Some("claude_code_only"));
    assert_eq!(usage.error_code.as_deref(), Some("claude_code_only"));
    assert_eq!(
        usage.error_message.as_deref(),
        Some("当前仅允许官方 Claude Code 客户端调用 Claude 模型。请使用 Claude 官方客户端。")
    );
    let details: serde_json::Value =
        serde_json::from_str(usage.error_details.as_deref().unwrap()).unwrap();
    assert_eq!(
        details["fail_reasons"],
        serde_json::json!(["invalid_user_id"])
    );
}

pub(super) async fn inbound_gate_log_blocked_client_rejection() {
    let (usage, body) = assert_inbound_gate_log(
        "req_client_blocked",
        HeaderMap::new(),
        br#"{"model":"claude-haiku-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}],"tools":[{"name":"mcp__openclaw__search","input_schema":{"type":"object"}}]}"#,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(body["error"]["code"], "client_blocked");
    assert_eq!(usage.final_state.as_deref(), Some("client_blocked"));
    assert_eq!(usage.error_code.as_deref(), Some("client_blocked"));
    assert_eq!(
        usage.error_message.as_deref(),
        Some("当前不支持 OpenClaw 客户端调用 Claude 模型。")
    );
    assert_eq!(usage.has_tools, Some(1));
}

pub(super) async fn inbound_gate_log_desktop_connection_probe() {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::USER_AGENT,
        http::HeaderValue::from_static("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0"),
    );
    headers.insert(
        "anthropic-version",
        http::HeaderValue::from_static("2023-06-01"),
    );
    let (usage, body) = assert_inbound_gate_log(
        "req_desktop_probe",
        headers,
        br#"{"model":"claude-haiku-4-5","max_tokens":1,"messages":[{"role":"user","content":"."}]}"#,
        StatusCode::OK,
    )
    .await;
    assert_eq!(body["content"][0]["text"], "OK");
    assert_eq!(usage.final_state.as_deref(), Some("verified"));
    assert_eq!(usage.via.as_deref(), Some("desktop-connection-probe"));
    assert_eq!(usage.error_code, None);
    assert_eq!(usage.error_message, None);
    assert_eq!(usage.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(usage.attempt_count, Some(0));
    assert_eq!(usage.upstream_status, None);
    assert_eq!((usage.input_tokens, usage.output_tokens), (0, 0));
    assert_eq!(
        usage.user_agent.as_deref(),
        Some("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0")
    );
}

pub(super) async fn inbound_gate_log_off_mode_writes_nothing() {
    // `logging.mode = off` only silences the log: the reject / local probe answer is unchanged.
    let (body, log_sink) = run_inbound_gate(
        "req_cco_off",
        HeaderMap::new(),
        br#"{"model":"claude-haiku-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
        StatusCode::FORBIDDEN,
        "off",
    )
    .await;
    assert_eq!(body["error"]["code"], "claude_code_only");
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::USER_AGENT,
        http::HeaderValue::from_static("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0"),
    );
    headers.insert(
        "anthropic-version",
        http::HeaderValue::from_static("2023-06-01"),
    );
    let (probe, probe_sink) = run_inbound_gate(
        "req_probe_off",
        headers,
        br#"{"model":"claude-haiku-4-5","max_tokens":1,"messages":[{"role":"user","content":"."}]}"#,
        StatusCode::OK,
        "off",
    )
    .await;
    assert_eq!(probe["content"][0]["text"], "OK");
    for sink in [&log_sink, &probe_sink] {
        assert!(sink.usage.lock().unwrap().is_empty());
        assert!(sink.debug.lock().unwrap().is_empty());
        assert!(sink.attempts.lock().unwrap().is_empty());
    }
}

pub(super) async fn wave3_sticky_beta_retry_prefix_cache_and_count_tokens_gates() {
    // Slot server: 1st request returns 400 rejecting `cache-diagnosis-2026-04-07`;
    // 2nd+ requests assert `cache-diagnosis-2026-04-07` and body `diagnostics` were stripped and return 200 OK!
    let call_no = Arc::new(AtomicUsize::new(0));
    let call_no_srv = Arc::clone(&call_no);
    let count_headers = Arc::new(Mutex::new(Vec::new()));
    let count_headers_srv = Arc::clone(&count_headers);
    let captured_betas: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_betas_srv = Arc::clone(&captured_betas);
    let captured_bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_bodies_srv = Arc::clone(&captured_bodies);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cn = Arc::clone(&call_no_srv);
            let counts = Arc::clone(&count_headers_srv);
            let betas = Arc::clone(&captured_betas_srv);
            let bodies = Arc::clone(&captured_bodies_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let cn = Arc::clone(&cn);
                            let counts = Arc::clone(&counts);
                            let betas = Arc::clone(&betas);
                            let bodies = Arc::clone(&bodies);
                            async move {
                                let req_path = req.uri().path().to_owned();
                                let beta_hdr = req
                                    .headers()
                                    .get("anthropic-beta")
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("")
                                    .to_owned();
                                let b = req.into_body().collect().await.unwrap().to_bytes();
                                let j: serde_json::Value =
                                    serde_json::from_slice(&b).unwrap_or_default();

                                let (status, resp_bytes) = if req_path.contains("count_tokens")
                                {
                                    let mut counts = counts.lock().unwrap();
                                    counts.push(beta_hdr);
                                    match counts.len() {
                                        1 => (StatusCode::BAD_REQUEST, Bytes::from_static(br#"{"error":{"message":"Unexpected value(s) 'cache-diagnosis-2026-04-07' for the 'anthropic-beta' header"}}"#)),
                                        2 => (StatusCode::OK, Bytes::from_static(br#"{"input_tokens":777}"#)),
                                        _ => (StatusCode::BAD_REQUEST, Bytes::from_static(br#"{"error":{"message":"Unexpected value(s) 'tool-provenance-2026-10-26' for the 'anthropic-beta' header"}}"#)),
                                    }
                                } else {
                                    let idx = cn.fetch_add(1, Ordering::SeqCst);
                                    betas.lock().unwrap().push(beta_hdr);
                                    bodies.lock().unwrap().push(j);
                                    if idx == 0 {
                                        (
                                            StatusCode::BAD_REQUEST,
                                            Bytes::from_static(
                                                br#"{"type":"error","error":{"type":"invalid_request_error","message":"Unexpected value(s) 'cache-diagnosis-2026-04-07' for the 'anthropic-beta' header"}}"#,
                                            ),
                                        )
                                    } else {
                                        (
                                            StatusCode::OK,
                                            Bytes::from_static(
                                                br#"{"id":"msg_w3_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":2}}"#,
                                            ),
                                        )
                                    }
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(resp_bytes))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": {
                "claude_code_only": true,
                "count_tokens": true,
                "count_tokens_mode": "passthrough",
                "home_path_unify": false,
                "blocked_clients": { "openclaw": true }
            },
            "anthropic": {
                "brand_sanitizer": {
                    "enabled": true,
                    "custom_rules": [
                        { "id": "r_acme", "pattern": "*ACME_SECRET*", "replacement": "CLEAN_CORP" }
                    ]
                }
            }
        }),
        ..MockFleetStore::default()
    };
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            virtual_cwd: Some("/workspace/slot-vm1".to_owned()),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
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

    let managed_key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_managed"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };

    // A) `/v1/messages/count_tokens` MUST enforce `claude_code_only` (403) on unverified clients!
    let ct_rejected = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_ct_rej"),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hello"}]}"#,
            ),
            api_key: managed_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_resp) = ct_rejected else {
        panic!("expected 403 on count_tokens");
    };
    assert_eq!(ct_resp.status, StatusCode::FORBIDDEN);

    // B) `#3141` Master key + `x-kin-pin-vm` (`panelDiagnostics`) bypasses `claude_code_only`!
    let master_key = ApiKeyAuthRecord {
        id: CompactString::const_new("__master__"),
        role: CompactString::const_new("master"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let mut pin_hdrs = HeaderMap::new();
    pin_hdrs.insert("x-kin-pin-vm", HeaderValue::from_static("vm1"));
    pin_hdrs.insert("x-session-id", HeaderValue::from_static("sess_prefix_w3"));

    let count_request = |id: &'static str| UnifiedRequestContext {
        request_id: CompactString::const_new(id),
        endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
        method: "POST".to_owned(),
        path: "/v1/messages/count_tokens".to_owned(),
        headers: pin_hdrs.clone(),
        raw_body: Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hello"}]}"#,
        ),
        api_key: master_key.clone(),
        client_ip: None,
        device_id: None,
    };
    let ct_master = runner
        .execute_unified(count_request("req_ct_master"))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_master_resp) = ct_master else {
        panic!("expected 200 on master pinned count_tokens");
    };
    assert_eq!(ct_master_resp.status, StatusCode::OK);
    let ct_json: serde_json::Value = serde_json::from_slice(&ct_master_resp.body).unwrap();
    assert_eq!(
        ct_json["input_tokens"], 8,
        "count_tokens must use local estimator even under legacy passthrough mode"
    );
    let result = runner
        .execute_unified(count_request("req_ct_passthrough"))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_pass_resp) = result else {
        panic!("expected immediate local response under legacy passthrough")
    };
    assert_eq!(ct_pass_resp.status, StatusCode::OK);
    let ct_pass_json: serde_json::Value = serde_json::from_slice(&ct_pass_resp.body).unwrap();
    assert_eq!(ct_pass_json["input_tokens"], 8);
    assert!(runner.sticky_rejected_betas_for("acct-vm1").is_empty());
    assert!(
        count_headers.lock().unwrap().is_empty(),
        "count_tokens must never dial upstream"
    );

    // C) Turn 1 triggers Sticky Beta 400 -> auto-strips `cache-diagnosis-2026-04-07` & `diagnostics`
    //    on same-slot retry, applies `ACME_SECRET -> CLEAN_CORP` + `virtual_cwd`, and confirms `#3106` prefix cache!
    let turn1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_w3_t1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: pin_hdrs.clone(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":64,"system":"ACME_SECRET line\nWorking directory: /Users/alice/myproj","messages":[{"role":"user","content":[{"type":"text","text":"Working directory: /Users/alice/myproj","cache_control":{"type":"ephemeral"}}]}]}"#,
            ),
            api_key: master_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(t1_resp) = turn1 else {
        panic!("expected 200 after sticky beta retry");
    };
    assert_eq!(t1_resp.status, StatusCode::OK);
    assert_eq!(call_no.load(Ordering::SeqCst), 2);
    {
        let betas = captured_betas.lock().unwrap();
        assert!(betas[0].contains("tool-provenance-2026-10-26"));
        assert!(betas[0].contains("cache-diagnosis-2026-04-07"));
        assert!(!betas[1].contains("cache-diagnosis-2026-04-07"));
        let bodies = captured_bodies.lock().unwrap();
        assert!(bodies[0].get("diagnostics").is_some());
        assert!(bodies[1].get("diagnostics").is_none());
        let body1_str = serde_json::to_string(&bodies[1]).unwrap();
        assert!(body1_str.contains("CLEAN_CORP"));
        assert!(!body1_str.contains("ACME_SECRET"));
        // CRAG ignores the explicit `virtual_cwd` and virtualizes the cross-OS `pwd` (#4560).
        assert!(body1_str.contains("/home/user/work/myproj"));
        assert!(!body1_str.contains("/Users/alice/myproj"));
        assert!(!body1_str.contains("/workspace/slot-vm1"));
    }

    // D) Turn 2 (moving `cache_control` off Turn 1!) reuses Turn 1 from `#3106` `SanitizerPrefixCache`!
    let turn2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_w3_t2"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: pin_hdrs,
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":64,"system":"ACME_SECRET line\nWorking directory: /Users/alice/myproj","messages":[{"role":"user","content":[{"type":"text","text":"Working directory: /Users/alice/myproj"}]},{"role":"assistant","content":[{"type":"text","text":"OK"}]},{"role":"user","content":[{"type":"text","text":"follow up","cache_control":{"type":"ephemeral"}}]}]}"#,
            ),
            api_key: master_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(t2_resp) = turn2 else {
        panic!("expected 200 on Turn 2");
    };
    assert_eq!(t2_resp.status, StatusCode::OK);
    let cache_stats = runner.sanitizer_prefix_cache().lock().unwrap().stats();
    assert!(
        cache_stats.system_hits >= 1 && cache_stats.turns_reused >= 1,
        "expected SanitizerPrefixCache system_hits >= 1 and turns_reused >= 1, got: {cache_stats:?}"
    );

    srv.abort();
}

async fn count_tokens_upstream(
    ct_hits_srv: Arc<AtomicUsize>,
    responses: Arc<tokio::sync::Semaphore>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    count_tokens_upstream_with(ct_hits_srv, responses, |_| {
        (StatusCode::OK, br#"{"input_tokens":4500}"#)
    })
    .await
}

async fn count_tokens_upstream_with(
    ct_hits_srv: Arc<AtomicUsize>,
    responses: Arc<tokio::sync::Semaphore>,
    responder: fn(usize) -> (StatusCode, &'static [u8]),
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&ct_hits_srv);
            let responses = Arc::clone(&responses);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |_req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            let responses = Arc::clone(&responses);
                            async move {
                                let hit = hits.fetch_add(1, Ordering::SeqCst);
                                let _permit = responses.acquire().await.unwrap();
                                let (status, body) = responder(hit);
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(
                                                    Bytes::from_static(body),
                                                ))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    (addr, srv)
}

pub(super) fn count_tokens_runner(
    engine: &Arc<SchedulerEngine>,
    addr: std::net::SocketAddr,
    mode: Option<&str>,
    logs: Arc<MockLogSink>,
) -> FailoverRunner {
    count_tokens_runner_with_gate(engine, addr, mode, logs, Arc::new(NoopPreDispatchGate))
}

fn count_tokens_runner_with_gate(
    engine: &Arc<SchedulerEngine>,
    addr: std::net::SocketAddr,
    mode: Option<&str>,
    logs: Arc<MockLogSink>,
    gate: Arc<dyn PreDispatchGate>,
) -> FailoverRunner {
    let mut fleet = MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": {
                "claude_code_only": false
            }
        }),
        ..MockFleetStore::default()
    };
    if let Some(mode) = mode {
        fleet.routing_raw["compatibility"]["count_tokens_mode"] = mode.into();
    }
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            virtual_cwd: Some("/workspace/slot-vm1".to_owned()),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    FailoverRunner::new(
        Arc::clone(engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs,
        gate,
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    )
}

fn count_tokens_request(id: &str) -> UnifiedRequestContext {
    let managed_key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_ct_modes"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    UnifiedRequestContext {
        request_id: CompactString::from(id),
        endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
        method: "POST".to_owned(),
        path: "/v1/messages/count_tokens".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(
            r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"你好世界"}]}"#
                .as_bytes(),
        ),
        api_key: managed_key,
        client_ip: None,
        device_id: None,
    }
}

pub(super) async fn count_tokens_modes_all_force_local_with_zero_upstream_hits() {
    let ct_hits = Arc::new(AtomicUsize::new(0));
    let (addr, srv) = count_tokens_upstream(
        Arc::clone(&ct_hits),
        Arc::new(tokio::sync::Semaphore::new(4)),
    )
    .await;
    let engine = sample_engine_with_claude_vm();

    // Missing mode, local, legacy calibrated, legacy passthrough, and unknown legacy value
    // all short-circuit locally with CJK-aware estimate == 13 and ZERO upstream hits.
    for (idx, mode) in [
        None,
        Some("local"),
        Some("calibrated"),
        Some("passthrough"),
        Some("legacy_unknown"),
    ]
    .into_iter()
    .enumerate()
    {
        let logs = Arc::new(MockLogSink::default());
        let runner = count_tokens_runner(&engine, addr, mode, Arc::clone(&logs));
        let res = runner
            .execute_unified(count_tokens_request(&format!("req_mode_{idx}")))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = res else {
            panic!("expected immediate local response for mode={mode:?}");
        };
        assert_eq!(resp.status, StatusCode::OK, "mode={mode:?}");
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(
            body["input_tokens"].as_u64(),
            Some(12),
            "mode={mode:?} must return local CJK estimate"
        );
        assert!(
            logs.usage.lock().unwrap().is_empty(),
            "count_tokens must not emit billing usage logs"
        );
        assert_eq!(engine.health().active_leases, 0);
    }
    assert_eq!(
        ct_hits.load(Ordering::SeqCst),
        0,
        "count_tokens must never dial mock upstream under any mode"
    );

    // Governance gates (`blocked_clients`) still apply before local short-circuit.
    let mut blocked_fleet = MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": {
                "claude_code_only": false,
                "count_tokens_mode": "calibrated",
                "blocked_clients": { "openclaw": true }
            }
        }),
        ..MockFleetStore::default()
    };
    blocked_fleet.vms.clear();
    let blocked_fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(blocked_fleet);
    let blocked_runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&blocked_fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&blocked_fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let mut blocked_req = count_tokens_request("req_blocked_openclaw");
    blocked_req.raw_body = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","system":"You are running inside OpenClaw.","messages":[{"role":"user","content":"hi"}]}"#,
    );
    let UnifiedExecutionOutcome::Immediate(blocked_resp) =
        blocked_runner.execute_unified(blocked_req).await.unwrap()
    else {
        panic!("expected 403 for blocked client");
    };
    assert_eq!(blocked_resp.status, StatusCode::FORBIDDEN);
    assert_eq!(ct_hits.load(Ordering::SeqCst), 0);

    srv.abort();
}

pub(super) async fn count_tokens_local_burst_never_acquires_leases_or_hits_upstream() {
    use futures_util::stream::{FuturesUnordered, StreamExt};

    let hits = Arc::new(AtomicUsize::new(0));
    let responses = Arc::new(tokio::sync::Semaphore::new(0));
    let (addr, srv) = count_tokens_upstream(Arc::clone(&hits), Arc::clone(&responses)).await;
    let engine = sample_engine_with_claude_vm();
    let logs = Arc::new(MockLogSink::default());
    let runner = count_tokens_runner(&engine, addr, Some("calibrated"), Arc::clone(&logs));
    let mut burst: FuturesUnordered<_> = (0..24)
        .map(|index| runner.execute_unified(count_tokens_request(&format!("burst-{index}"))))
        .collect();
    tokio::time::timeout(Duration::from_secs(10), async {
        for _ in 0..24 {
            let result = burst.next().await.unwrap().expect("local count");
            let UnifiedExecutionOutcome::Immediate(response) = result else {
                panic!("expected local response");
            };
            assert_eq!(response.status, StatusCode::OK);
            let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(body, serde_json::json!({"input_tokens": 12}));
        }
    })
    .await
    .expect("count_tokens burst stalled");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert!(logs.usage.lock().unwrap().is_empty());
    srv.abort();
}

pub(super) async fn count_tokens_returns_200_locally_even_when_no_accounts_are_available() {
    for telemetry in [
        NodeTelemetryUpdate {
            schedulable: Some(false),
            unschedulable_reason: Some(Some("no_credential".into())),
            ..Default::default()
        },
        NodeTelemetryUpdate {
            kernel_busy: Some(true),
            external_in_flight: Some(2),
            ..Default::default()
        },
        NodeTelemetryUpdate {
            quota_util_5h_pct: Some(100.0),
            external_in_flight: Some(2),
            ..Default::default()
        },
        NodeTelemetryUpdate {
            runtime_max_concurrency: Some(Some(0)),
            ..Default::default()
        },
    ] {
        let engine = sample_engine_with_claude_vm_and_telemetry(vec![NodeTelemetryUpdate {
            node_key: "claude_vm:vm1".into(),
            ..telemetry
        }]);
        let logs = Arc::new(MockLogSink::default());
        let runner =
            count_tokens_runner(&engine, ([127, 0, 0, 1], 1).into(), None, Arc::clone(&logs));
        let UnifiedExecutionOutcome::Immediate(resp) = runner
            .execute_unified(count_tokens_request("unavailable"))
            .await
            .unwrap()
        else {
            panic!("expected immediate local count_tokens response");
        };
        assert_eq!(resp.status, StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body, serde_json::json!({"input_tokens": 12}));
        assert!(logs.usage.lock().unwrap().is_empty());
        assert_eq!(engine.health().active_leases, 0);
    }
}

pub(super) async fn anthropic_over_1m_context_rejected_locally_before_dispatch_while_count_tokens_passes()
 {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                hits.fetch_add(1, Ordering::SeqCst);
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                                    br#"{"id":"msg_unexpected","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
                                                )))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": { "count_tokens": true }
        }),
        ..MockFleetStore::default()
    };
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_ctx_guard"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    for _ in 0..crate::context_limit::MIN_MODEL_CALIBRATION_SAMPLES {
        runner.context_calibration().record_sample(
            "claude-sonnet-5-5",
            "seed",
            200_000,
            200_000,
            145_500,
            false,
        );
    }

    let huge_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": "alpha beta gamma delta 12345 ".repeat(200_000) }]
        }))
        .unwrap(),
    );

    // 1. `/v1/messages` exceeding 1,000,000 tokens is rejected locally with HTTP 400.
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_over_1m"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: huge_body.clone(),
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
        panic!("expected local 400 rejection for >1M prompt");
    };
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        resp.headers
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );
    let err_body = String::from_utf8_lossy(&resp.body);
    assert!(
        err_body.contains("prompt is too long"),
        "expected prompt is too long message: {err_body}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "must never hit upstream");
    assert_eq!(engine.health().active_leases, 0);
    {
        let usage_logs = logs.usage.lock().unwrap();
        assert_eq!(
            usage_logs.last().and_then(|r| r.final_state.as_deref()),
            Some("context_length_exceeded")
        );
    }

    // 2. `/v1/messages/count_tokens` is exempt from the >1M block and returns HTTP 200 locally.
    let ct_outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_over_1m_ct"),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            headers: HeaderMap::new(),
            raw_body: huge_body,
            api_key: key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_resp) = ct_outcome else {
        panic!("expected immediate local count_tokens 200");
    };
    assert_eq!(ct_resp.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    srv.abort();
}

pub(super) async fn pre_dispatch_context_limit_uses_per_model_window_and_formats_all_protocols() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                hits.fetch_add(1, Ordering::SeqCst);
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                                    br#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-opus-5-6","content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":2}}"#,
                                                )))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": { "count_tokens": true }
        }),
        ..MockFleetStore::default()
    };
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_ctx_per_model"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    for model_id in [
        "claude-haiku-4-5-20251001",
        "claude-opus-5-6",
        "claude-haiku-5-5",
        "gpt-6.3-verified",
    ] {
        for _ in 0..crate::context_limit::MIN_MODEL_CALIBRATION_SAMPLES {
            runner
                .context_calibration()
                .record_sample(model_id, "seed", 200_000, 200_000, 145_500, false);
        }
    }

    let medium_300k_text =
        "fn check_token_budget(idx: usize, val: u64) -> bool { val > 200_000 } // 检查\n"
            .repeat(18_000);

    // 1. Anthropic `claude-haiku-4-5-20251001` (200k window -> 97% = 194k threshold) AND alias `haiku` are rejected locally.
    for model in ["claude-haiku-4-5-20251001", "haiku"] {
        let body = Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": model,
                "max_tokens": 1024,
                "messages": [{ "role": "user", "content": &medium_300k_text }]
            }))
            .unwrap(),
        );
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req_haiku_{model}")),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: body,
                api_key: key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected immediate 400 for {model} >194k");
        };
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "model={model}");
        assert_eq!(
            resp.headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
        let v: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        let msg = v["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.starts_with("prompt is too long: ") && msg.contains(" tokens > 194000 maximum"),
            "unexpected Anthropic message for {model}: {msg}"
        );
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "200k-capped models must not hit upstream"
    );
    assert_eq!(engine.health().active_leases, 0);
    {
        let usage = logs.usage.lock().unwrap();
        let last = usage.last().expect("usage log recorded");
        assert_eq!(last.via.as_deref(), Some("local_context_guard"));
        assert_eq!(last.final_state.as_deref(), Some("context_length_exceeded"));
        assert_eq!(last.attempt_count, Some(0));
        assert!(last.total_cost.unwrap_or(0.0) == 0.0);
        let details: serde_json::Value =
            serde_json::from_str(last.error_details.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(details["max_context_tokens"], 200_000);
        assert_eq!(details["threshold_tokens"], 194_000);
        assert!(details["estimated_tokens"].as_u64().unwrap_or(0) > 194_000);
    }

    // 2. Same ~300k prompt on `claude-opus-5-6` (1M window) MUST pass to upstream.
    let opus_ok_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-opus-5-6",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": &medium_300k_text }]
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_opus_300k_ok"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: opus_ok_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ok_resp) = out else {
        panic!("expected non-stream 200 OK for 300k prompt on 1M model");
    };
    assert_eq!(ok_resp.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 3. Unknown model with clearly >1M lower-bound tokens MUST NOT be blocked locally.
    let over_1m_text =
        "fn overflow_payload(k: u64) -> u64 { k + 123456 } // 超长文本\n".repeat(175_000);
    let unknown_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-unknown-future-9",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": &over_1m_text }]
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_unknown_model"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: unknown_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(unk_resp) = out else {
        panic!("expected unknown model to pass through to upstream");
    };
    assert_eq!(unk_resp.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 4. OpenAI Chat (`/v1/chat/completions`) >200k on `claude-haiku-4-5-20251001` -> HTTP 400 `context_length_exceeded`.
    let chat_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "messages": [{ "role": "user", "content": &medium_300k_text }]
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_oai_chat_over"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: chat_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(chat_resp) = out else {
        panic!("expected immediate 400 for OpenAI Chat");
    };
    assert_eq!(chat_resp.status, StatusCode::BAD_REQUEST);
    let chat_v: serde_json::Value = serde_json::from_slice(&chat_resp.body).unwrap();
    assert_eq!(chat_v["error"]["code"], "context_length_exceeded");
    assert_eq!(chat_v["error"]["type"], "invalid_request_error");
    assert!(
        chat_v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("estimated")
    );

    // 5. OpenAI Responses non-streaming -> HTTP 400 JSON `context_length_exceeded`.
    let resp_nonstream_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "stream": false,
            "input": &medium_300k_text
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_oai_resp_nonstream"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: resp_nonstream_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(rn_resp) = out else {
        panic!("expected immediate 400 for Responses non-stream");
    };
    assert_eq!(rn_resp.status, StatusCode::BAD_REQUEST);
    let rn_v: serde_json::Value = serde_json::from_slice(&rn_resp.body).unwrap();
    assert_eq!(rn_v["error"]["code"], "context_length_exceeded");

    // 6. OpenAI Responses streaming HTTP (`stream: true`) -> HTTP 200 SSE `event: response.failed` with `context_length_exceeded`.
    let resp_stream_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "stream": true,
            "input": &medium_300k_text
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_oai_resp_stream"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: resp_stream_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(rs_resp) = out else {
        panic!("expected immediate SSE response.failed for streaming Responses");
    };
    assert_eq!(rs_resp.status, StatusCode::OK);
    let ct = rs_resp
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("text/event-stream"),
        "expected SSE content-type, got: {ct}"
    );
    let sse_text = String::from_utf8_lossy(&rs_resp.body);
    assert!(
        sse_text.contains("event: response.failed"),
        "got: {sse_text}"
    );
    assert!(
        sse_text.contains("\"code\":\"context_length_exceeded\""),
        "got: {sse_text}"
    );
    assert!(!sse_text.contains("response.completed"), "got: {sse_text}");
    assert!(!sse_text.contains("[DONE]"), "got: {sse_text}");

    // 7. OpenAI Responses WebSocket -> JSON 400 (parsed by ws_rendered_error_frame).
    let resp_ws_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "type": "response.create",
            "model": "claude-haiku-4-5-20251001",
            "stream": true,
            "input": &medium_300k_text
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_oai_resp_ws"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesWs,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: resp_ws_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ws_resp) = out else {
        panic!("expected immediate JSON 400 for Responses WS");
    };
    assert_eq!(ws_resp.status, StatusCode::BAD_REQUEST);
    let ws_v: serde_json::Value = serde_json::from_slice(&ws_resp.body).unwrap();
    assert_eq!(ws_v["error"]["code"], "context_length_exceeded");

    // 8. Gemini single-turn uncalibrated request does NOT reject via lower_bound
    //    (Gemini protocol error formatting + prior_turn_delta interception are verified in
    //     `context_limit::tests::estimator_calibration_boundary_media_pdf_thinking_and_compaction`).
    //    Skip dispatching to a non-existent Gemini VM here and proceed to Case 9 (`claude-haiku-5-5`).

    // 9. `claude-haiku-5-5` with ~250k tokens MUST pass (100k in seed is pricing tier; upstream accepts >368k).
    let haiku55_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": &medium_300k_text }]
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_haiku55_ok"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: haiku55_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(h55_resp) = out else {
        panic!("expected 200 OK for claude-haiku-5-5 300k prompt");
    };
    assert_eq!(h55_resp.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    // 10. Wired live `model_context_window` resolver enforces OpenAI verified `metadata.max_context_window`
    //     on streaming Responses while leaving stale 272k-only GPT models unblocked.
    let gpt_policy_doc = serde_json::json!({
        "models": {
            "gpt-6.3-verified": {
                "capabilities": { "context_window": 272_000 },
                "metadata": { "max_context_window": 200_000 }
            }
        }
    });
    let _ = runner
        .model_context_window
        .set(Arc::new(move |family, raw_model, _wants_1m| match family {
            ModelFamily::Openai => crate::context_limit::resolve_openai_context_window_from_doc(
                &gpt_policy_doc,
                raw_model,
            ),
            _ => None,
        }));
    let gpt_over_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "gpt-6.3-verified",
            "stream": true,
            "input": &medium_300k_text
        }))
        .unwrap(),
    );
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_gpt_verified_over"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: gpt_over_body,
            api_key: key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(gpt_resp) = out else {
        panic!("expected immediate SSE response.failed for verified OpenAI model >200k");
    };
    assert_eq!(gpt_resp.status, StatusCode::OK);
    let gpt_sse = String::from_utf8_lossy(&gpt_resp.body);
    assert!(gpt_sse.contains("event: response.failed"), "got: {gpt_sse}");
    assert!(
        gpt_sse.contains("\"code\":\"context_length_exceeded\""),
        "got: {gpt_sse}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        3,
        "all blocked requests must hit upstream 0 times"
    );
    srv.abort();
}

pub(super) async fn pre_dispatch_context_limit_middle_zone_prior_turn_delta_and_compact_recovery() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                                // Turn 1 returns real upstream usage of 998,000 total input tokens.
                                let body = if n == 1 {
                                    r#"{"id":"msg_t1","type":"message","role":"assistant","model":"claude-opus-5-6","content":[{"type":"text","text":"Ack turn 1"}],"stop_reason":"end_turn","usage":{"input_tokens":1000,"cache_read_input_tokens":997000,"output_tokens":2000}}"#
                                } else {
                                    r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-opus-5-6","content":[{"type":"text","text":"Compacted OK"}],"stop_reason":"end_turn","usage":{"input_tokens":500,"output_tokens":20}}"#
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(Bytes::from(
                                                    body.as_bytes().to_vec(),
                                                )))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_ctx_middle"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };

    let mut headers = HeaderMap::new();
    headers.insert(
        "x-session-id",
        http::HeaderValue::from_static("sess-near-1m"),
    );

    // Turn 1: ~860k calibrated / ~720k lower_bound (middle zone, below 1M lower bound) -> passes to upstream,
    // upstream reports real usage = 998,000 input tokens.
    let base_chunk =
        "The quick brown fox jumps over the lazy dog in production logs. ".repeat(48_000);
    let turn1_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-opus-5-6",
            "max_tokens": 1024,
            "system": [{"type":"text", "text":"x-anthropic-billing-header: cc_version=2.1.321; cch=abcde;"}],
            "messages": [
                {
                    "role": "user",
                    "content": [{ "type": "text", "text": &base_chunk, "cache_control": { "type": "ephemeral" } }]
                }
            ]
        }))
        .unwrap(),
    );
    let out1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_t1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: turn1_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r1) = out1 else {
        panic!("expected turn 1 200 OK");
    };
    assert_eq!(r1.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Turn 2: SAME prefix (even with cache_control moved!) + ~15,000 lower-bound tokens of new user text.
    // Total lower bound alone is STILL < 1M, but prior real 998k + 15k delta > 1M -> MUST reject locally!
    let delta_15k = "let value_alpha: u64 = 12345; // 追加内容\n".repeat(3_500);
    let turn2_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-opus-5-6",
            "max_tokens": 1024,
            "system": [{"type":"text", "text":"x-anthropic-billing-header: cc_version=2.1.321; cch=12345;"}],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": &base_chunk }] },
                { "role": "assistant", "content": "Ack turn 1" },
                {
                    "role": "user",
                    "content": [{ "type": "text", "text": &delta_15k, "cache_control": { "type": "ephemeral" } }]
                }
            ]
        }))
        .unwrap(),
    );
    let out2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_t2_overflow"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: turn2_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r2) = out2 else {
        panic!("expected turn 2 local 400 via prior-turn baseline + delta");
    };
    assert_eq!(r2.status, StatusCode::BAD_REQUEST);
    assert_eq!(r2.headers["x-should-retry"], "false");
    let r2_v: serde_json::Value = serde_json::from_slice(&r2.body).unwrap();
    assert_eq!(r2_v["error"]["type"], "invalid_request_error");
    let r2_msg = r2_v["error"]["message"].as_str().unwrap_or("");
    assert!(
        r2_msg.starts_with("prompt is too long: ") && r2_msg.contains(" > 970000 maximum"),
        "unexpected turn 2 message: {r2_msg}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "turn 2 must NOT hit upstream"
    );

    // Turn 3: `/compact` request on the SAME session (shorter summary request) MUST pass normally!
    let turn3_compact = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-opus-5-6",
            "max_tokens": 1024,
            "messages": [
                { "role": "user", "content": "Please compact this conversation into a concise summary." }
            ]
        }))
        .unwrap(),
    );
    let out3 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_t3_compact"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: turn3_compact,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r3) = out3 else {
        panic!("expected /compact to succeed");
    };
    assert_eq!(r3.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Turn 4: Anthropic history containing >1M lower-bound tokens BEFORE a `compaction` block and only 1k after MUST pass!
    let giant_old = "fn old_history(x: u64) -> u64 { x * 2 } // 历史\n".repeat(200_000);
    let turn4_compacted = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-opus-5-6",
            "max_tokens": 1024,
            "messages": [
                { "role": "user", "content": &giant_old },
                {
                    "role": "assistant",
                    "content": [{ "type": "compaction", "content": "Compacted summary of earlier work." }]
                },
                { "role": "user", "content": "Continue with step 2." }
            ]
        }))
        .unwrap(),
    );
    let out4 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_t4_compaction_block"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: turn4_compacted,
            api_key: key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r4) = out4 else {
        panic!("expected post-compaction-block request to pass");
    };
    assert_eq!(r4.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    srv.abort();
}

pub(super) async fn pre_dispatch_context_limit_bypasses_shrinking_context_management_and_skips_baseline()
 {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                hits.fetch_add(1, Ordering::SeqCst);
                                let resp_bytes = Bytes::from_static(
                                    br#"{"id":"msg_ctx_mgmt","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":199000,"output_tokens":32}}"#,
                                );
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(resp_bytes))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_ctx_mgmt"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let mut headers = HeaderMap::new();
    headers.insert("x-session-id", HeaderValue::from_static("sess-ctx-mgmt"));
    for _ in 0..crate::context_limit::MIN_MODEL_CALIBRATION_SAMPLES {
        runner.context_calibration().record_sample(
            "claude-haiku-4-5-20251001",
            "seed",
            200_000,
            200_000,
            29_100,
            false,
        );
    }

    let huge_over_200k = "alpha beta gamma delta 1234567890 中文测试 ".repeat(28_000);

    // 1. With `clear_tool_uses_20250919`, upstream trims tool uses before counting -> MUST NOT reject locally!
    let clear_tools_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "context_management": {
                "edits": [{ "type": "clear_tool_uses_20250919" }]
            },
            "messages": [{ "role": "user", "content": &huge_over_200k }]
        }))
        .unwrap(),
    );
    let out1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cm_clear_tools"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: clear_tools_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r1) = out1 else {
        panic!("expected 200 OK when context_management has clear_tool_uses");
    };
    assert_eq!(r1.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. With `compact_20260112`, upstream compacts before counting -> MUST NOT reject locally!
    let compact_edit_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "context_management": {
                "edits": [{ "type": "compact_20260112" }]
            },
            "messages": [{ "role": "user", "content": &huge_over_200k }]
        }))
        .unwrap(),
    );
    let out2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cm_compact"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: compact_edit_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r2) = out2 else {
        panic!("expected 200 OK when context_management has compact edit");
    };
    assert_eq!(r2.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 3. A shrinking-edit turn MUST NOT record its returned usage (199,000) as a session baseline:
    //    Send a middle-zone turn WITH `clear_tool_uses_20250919`, then follow with same prefix + 15k delta
    //    WITHOUT `context_management` -> since no baseline was recorded on the shrinking turn, Turn 3b MUST pass!
    let mid_text = "alpha beta gamma delta 1234567890 ".repeat(9_000);
    let turn3a_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "context_management": {
                "edits": [{ "type": "clear_tool_uses_20250919" }]
            },
            "messages": [{ "role": "user", "content": &mid_text }]
        }))
        .unwrap(),
    );
    let out3a = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cm_no_baseline_a"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: turn3a_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r3a) = out3a else {
        panic!("expected 200 OK on shrinking-edit turn 3a");
    };
    assert_eq!(r3a.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    let delta_text = "alpha beta gamma delta 1234567890 ".repeat(2_500);
    let turn3b_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "messages": [
                { "role": "user", "content": &mid_text },
                { "role": "assistant", "content": "ok" },
                { "role": "user", "content": &delta_text }
            ]
        }))
        .unwrap(),
    );
    let out3b = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cm_no_baseline_b"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: turn3b_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r3b) = out3b else {
        panic!("expected 200 OK on turn 3b because shrinking-edit turn 3a must not seed baseline");
    };
    assert_eq!(r3b.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 4);

    // 4. Non-shrinking default `clear_thinking_20251015` with `keep: "all"` STILL intercepts truly over-limit payloads,
    //    whereas `clear_thinking_20251015` with shrinking `keep` (`thinking_turns`) bypasses local reject!
    let keep_turns_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "context_management": {
                "edits": [{ "type": "clear_thinking_20251015", "keep": { "type": "thinking_turns", "value": 1 } }]
            },
            "messages": [{ "role": "user", "content": &huge_over_200k }]
        }))
        .unwrap(),
    );
    let out4a = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cm_keep_turns"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            raw_body: keep_turns_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r4a) = out4a else {
        panic!("expected 200 OK when clear_thinking has shrinking keep");
    };
    assert_eq!(r4a.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 5);

    let keep_all_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "context_management": {
                "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }]
            },
            "messages": [{ "role": "user", "content": &huge_over_200k }]
        }))
        .unwrap(),
    );
    let out4 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cm_keep_all"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: keep_all_body,
            api_key: key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r4) = out4 else {
        panic!("expected 400 local reject when edit is non-shrinking keep=all");
    };
    assert_eq!(r4.status, StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 5);
    srv.abort();
}

pub(super) async fn pre_dispatch_context_limit_prior_response_delta_no_double_count_and_ignores_reasoning()
 {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                                // Turn 1 reports 170k input_tokens (which ALREADY includes large instructions+tools)
                                // and 50k output_tokens (e.g. mostly reasoning tokens that may NOT carry into Turn 2).
                                let resp_body = format!(
                                    r#"{{"id":"resp_turn_{n}","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[{{"type":"text","text":"ok"}}],"stop_reason":"end_turn","usage":{{"input_tokens":170000,"output_tokens":50000}}}}"#
                                );
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(Bytes::from(
                                                    resp_body,
                                                )))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_prev_resp"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };

    let big_instructions = "alpha beta gamma delta 1234567890 ".repeat(8_000);
    let big_tools = serde_json::json!([
        {
            "type": "function",
            "name": "workspace_tool",
            "description": "alpha beta gamma delta 1234567890 ".repeat(6_000),
            "parameters": { "type": "object", "properties": { "q": { "type": "string" } } }
        }
    ]);

    // Turn 1: fresh OpenAI Responses request with large instructions + tools (200k window).
    // Upstream returns id="resp_turn_1", input_tokens=170_000, output_tokens=50_000 (reasoning).
    let turn1_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "stream": false,
            "instructions": &big_instructions,
            "tools": &big_tools,
            "input": "Initial question"
        }))
        .unwrap(),
    );
    let out1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_prev_t1"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: turn1_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r1) = out1 else {
        panic!("expected turn 1 200 OK");
    };
    assert_eq!(r1.status, StatusCode::OK);
    let r1_v: serde_json::Value = serde_json::from_slice(&r1.body).unwrap();
    let resp_id_1 = r1_v["id"].as_str().expect("response id").to_owned();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Turn 2: Resends SAME big instructions + tools + `previous_response_id` + tiny new `input`.
    // Real usage is ~170k + tiny delta <= 200k! Must NOT double-count instructions/tools or reasoning output_tokens!
    let turn2_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "stream": false,
            "previous_response_id": &resp_id_1,
            "instructions": &big_instructions,
            "tools": &big_tools,
            "input": "Short follow-up"
        }))
        .unwrap(),
    );
    let out2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_prev_t2_ok"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: turn2_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r2) = out2 else {
        panic!("expected turn 2 200 OK (no double-counting of instructions/tools/reasoning)");
    };
    assert_eq!(
        r2.status,
        StatusCode::OK,
        "Turn 2 must NOT false-reject when instructions/tools are resent: {}",
        String::from_utf8_lossy(&r2.body)
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Turn 3: SAME big instructions + tools + `previous_response_id` + HUGE new `input` (>45k lower-bound tokens).
    // 170k + 45k > 200k -> genuinely over limit, MUST reject locally with 0 upstream hits!
    let big_new_input = "alpha beta gamma delta 1234567890 中文追加 ".repeat(11_000);
    let turn3_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "stream": false,
            "previous_response_id": &resp_id_1,
            "instructions": &big_instructions,
            "tools": &big_tools,
            "input": &big_new_input
        }))
        .unwrap(),
    );
    let out3 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_prev_t3_over"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: turn3_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r3) = out3 else {
        panic!("expected turn 3 local 400 rejection");
    };
    assert_eq!(r3.status, StatusCode::BAD_REQUEST);
    let r3_v: serde_json::Value = serde_json::from_slice(&r3.body).unwrap();
    assert_eq!(r3_v["error"]["code"], "context_length_exceeded");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "Turn 3 over-limit must NOT hit upstream"
    );

    // Turn 4: If caller drops `tools` on `previous_response_id` (shrinking header vs Turn 1),
    // prior_response_delta must NOT assume Turn 1's 170k still applies -> MUST allow!
    let turn4_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "stream": false,
            "previous_response_id": &resp_id_1,
            "instructions": "Short instructions",
            "input": &big_new_input
        }))
        .unwrap(),
    );
    let out4 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_prev_t4_shrunk_tools"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: turn4_body,
            api_key: key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r4) = out4 else {
        panic!("expected turn 4 200 OK when instructions/tools shrank");
    };
    assert_eq!(r4.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    srv.abort();
}

pub(super) async fn pre_dispatch_context_limit_runtime_calibration_observe_mode_and_compaction_bypass()
 {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let body_bytes =
                                    req.into_body().collect().await.unwrap().to_bytes();
                                let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                                let body_str = String::from_utf8_lossy(&body_bytes);
                                // Simulate an upstream 400 overflow on request #16 to verify 400-based calibration.
                                let (status, resp_bytes) = if n == 16 {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        Bytes::from_static(
                                            br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 215000 tokens > 200000 maximum"}}"#,
                                        ),
                                    )
                                } else {
                                    // Small prompts (~10k raw, ~48KB) carry +5k fixed overhead (~15k real = 1.5x);
                                    // Large calibration prompts (~40k raw, ~192KB) have ~1.2x (~48k real);
                                    // Near-limit prompts (>400KB) have 196k real.
                                    let real_in = if body_str.len() > 400_000 {
                                        196_000u64
                                    } else if body_str.len() > 120_000 {
                                        48_000u64
                                    } else {
                                        15_000u64
                                    };
                                    let json_body = format!(
                                        r#"{{"id":"msg_cal_{n}","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[{{"type":"text","text":"ok"}}],"stop_reason":"end_turn","usage":{{"input_tokens":{real_in},"output_tokens":16}}}}"#
                                    );
                                    (StatusCode::OK, Bytes::from(json_body))
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(resp_bytes))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore {
        routing_raw: serde_json::json!({
            "compatibility": { "count_tokens": true },
            "context_limit": { "action": "block", "threshold_tokens": 970_000 }
        }),
        ..MockFleetStore::default()
    };
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_cal_live"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };

    // ~170k raw tokens: under 194k raw, but after 1.2x calibration -> ~204k > 194k!
    let borderline_text = "alpha beta gamma delta 12345 ".repeat(28_000);
    let large_over_raw = "alpha beta gamma delta 12345 ".repeat(34_000); // ~205k raw

    // 1. Before calibration reaches 8 samples, even a ~205k request on 200k model MUST NOT block
    //    (auto-downgrades to observe-only and logs reconciliation details!).
    let uncal_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": &large_over_raw }]
        }))
        .unwrap(),
    );
    let out_uncal = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_uncal_1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: uncal_body.clone(),
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r_uncal) = out_uncal else {
        panic!("expected uncalibrated request to pass through");
    };
    assert_eq!(r_uncal.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    {
        let u = logs.usage.lock().unwrap();
        let last = u.last().unwrap();
        let ed: serde_json::Value =
            serde_json::from_str(last.error_details.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(
            ed["context_limit_observe"]["effective_action"],
            "observe_uncalibrated"
        );
        assert_eq!(ed["context_limit_observe"]["calibration_ready"], false);
        assert_eq!(
            ed["context_limit_observe"]["calibration_scope"],
            "uncalibrated_large"
        );
        assert_eq!(ed["context_limit_observe"]["calibration_samples"], 0);
        assert_eq!(ed["context_limit_observe"]["calibration_small_samples"], 0);
        assert_eq!(
            ed["context_limit_observe"]["calibration_min_raw_tokens"],
            29_100
        );
        assert_eq!(ed["context_limit_observe"]["would_block"], true);
        assert_eq!(ed["context_limit_observe"]["upstream_real_tokens"], 196_000);
    }

    // 1b. Feed 8 small requests (~10k raw < 29.1k large floor) with +5k fixed overhead (1.5x).
    //     These must NEVER activate blocking calibration, even after 8 samples!
    let small_text = "alpha beta gamma delta 12345 ".repeat(1_650); // ~10k raw tokens
    let small_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": &small_text }]
        }))
        .unwrap(),
    );
    for idx in 2..=9 {
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req_small_{idx}")),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: small_body.clone(),
                api_key: key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(r) = out else {
            panic!("expected 200 on small turn {idx}");
        };
        assert_eq!(r.status, StatusCode::OK);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 9);

    // 2. Feed 6 large 200s (~40k raw >= 29.1k -> 48k real = 1.2x) + 1 upstream 400 (#16, ~170k raw -> 215k real).
    //    Together with request #1 (large ~205k raw), model large calibration reaches 8 samples!
    let large_cal_text = "alpha beta gamma delta 12345 ".repeat(6_600); // ~40k raw tokens
    let large_cal_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": &large_cal_text }]
        }))
        .unwrap(),
    );
    for idx in 10..=15 {
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req_cal_{idx}")),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: large_cal_body.clone(),
                api_key: ApiKeyAuthRecord {
                    id: CompactString::from(format!("k_other_{idx}")),
                    ..key.clone()
                },
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(r) = out else {
            panic!("expected 200 on calibration turn {idx}");
        };
        assert_eq!(r.status, StatusCode::OK);
    }
    let overflow_400_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": &borderline_text }]
        }))
        .unwrap(),
    );
    let out16 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cal_400_16"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: overflow_400_body.clone(),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("k_other_16"),
                ..key.clone()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r16) = out16 else {
        panic!("expected upstream 400 on turn 16");
    };
    assert_eq!(r16.status, StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 16);

    // 3. Large calibration is now READY (~1.2x factor)! The ~170k raw prompt calibrates to ~204k > 194k
    //    and is blocked locally BEFORE slot acquisition, using `large_model` (NOT key's 1.5x small samples)!
    let out_blocked = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cal_blocked"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: overflow_400_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r_blk) = out_blocked else {
        panic!("expected local 400 after large calibration reached 8 samples");
    };
    assert_eq!(r_blk.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        16,
        "calibrated local block must NOT hit upstream"
    );
    {
        let u = logs.usage.lock().unwrap();
        let last = u.last().unwrap();
        let ed: serde_json::Value =
            serde_json::from_str(last.error_details.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(ed["calibration_ready"], true);
        assert_eq!(ed["calibration_scope"], "large_model");
        assert_eq!(ed["calibration_samples"], 8);
        assert_eq!(ed["calibration_small_samples"], 8);
        assert_eq!(ed["calibration_min_raw_tokens"], 29_100);
    }

    // 4. Compaction request carrying the exact same oversized history MUST pass through (200 OK)!
    let compact_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1024,
            "messages": [
                { "role": "user", "content": &borderline_text },
                { "role": "assistant", "content": "Ack" },
                { "role": "user", "content": "Your task is to create a detailed summary of the conversation so far, keeping file paths and decisions." }
            ]
        }))
        .unwrap(),
    );
    let out_cmp = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cal_compact_pass"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: compact_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(r_cmp) = out_cmp else {
        panic!("expected compaction request to bypass local block");
    };
    assert_eq!(r_cmp.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 17);

    // 5. `/v1/messages/count_tokens` uses stratified calibration:
    //    - small (~10k raw) uses small_model_key (~1.5x -> ~15k)
    //    - large (~40k raw) uses large_model (~1.2x -> ~48k, NOT inflated by 1.5x small ratio!)
    let ct_small_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_ct_small_cal"),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            headers: HeaderMap::new(),
            raw_body: small_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_small_resp) = ct_small_out else {
        panic!("expected local small count_tokens 200");
    };
    assert_eq!(ct_small_resp.status, StatusCode::OK);
    let ct_small_v: serde_json::Value = serde_json::from_slice(&ct_small_resp.body).unwrap();
    let ct_small_tok = ct_small_v["input_tokens"].as_u64().unwrap_or(0);
    assert!(
        (13_500..=16_500).contains(&ct_small_tok),
        "small count_tokens must use ~1.5x small calibration on ~10k raw prompt, got {ct_small_tok}"
    );

    let ct_large_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_ct_large_cal"),
            endpoint_kind: InboundEndpointKind::AnthropicCountTokens,
            method: "POST".to_owned(),
            path: "/v1/messages/count_tokens".to_owned(),
            headers: HeaderMap::new(),
            raw_body: large_cal_body,
            api_key: key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ct_large_resp) = ct_large_out else {
        panic!("expected local large count_tokens 200");
    };
    assert_eq!(ct_large_resp.status, StatusCode::OK);
    let ct_large_v: serde_json::Value = serde_json::from_slice(&ct_large_resp.body).unwrap();
    let ct_large_tok = ct_large_v["input_tokens"].as_u64().unwrap_or(0);
    assert!(
        (44_000..=52_000).contains(&ct_large_tok),
        "large count_tokens must use ~1.2x large calibration (~48k), not 1.5x small (~60k), got {ct_large_tok}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 17);

    srv.abort();
}

pub(super) async fn claude_tool_continuation_breaker_stops_retry_storm_after_unauthorized_400_and_allows_fresh_turn()
 {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let b = req.into_body().collect().await.unwrap().to_bytes();
                                let idx = hits.fetch_add(1, Ordering::SeqCst);
                                let body_str = String::from_utf8_lossy(&b);
                                let (status, resp_bytes) = if idx == 0
                                    || body_str.contains("\"tool_result\"")
                                {
                                    (
                                        StatusCode::BAD_REQUEST,
                                        Bytes::from_static(
                                            br#"{"type":"error","error":{"type":"invalid_request_error","message":"provider stop did not authorize tool continuation"}}"#,
                                        ),
                                    )
                                } else {
                                    (
                                        StatusCode::OK,
                                        Bytes::from_static(
                                            br#"{"id":"msg_fresh_ok","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Fresh turn succeeded"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":4}}"#,
                                        ),
                                    )
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(resp_bytes))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = sample_engine_with_claude_vm();
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-vm1")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_cont_breaker"),
        role: CompactString::const_new("user"),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let mut hdrs = HeaderMap::new();
    hdrs.insert("x-session-id", HeaderValue::from_static("sess_cont_loop"));

    let cont_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 1024,
            "tools": [{ "name": "Bash", "input_schema": { "type": "object" } }],
            "messages": [
                { "role": "user", "content": "run ls" },
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_denied_1", "name": "Bash", "input": {} }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_denied_1", "content": "ok" }] }
            ]
        }))
        .unwrap(),
    );

    // 1. First attempt hits upstream and receives CRAG `"provider stop did not authorize tool continuation"` 400.
    let first = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cont_1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: hdrs.clone(),
            raw_body: cont_body.clone(),
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(first_resp) = first else {
        panic!("expected 400 from first unauthorized continuation");
    };
    assert_eq!(first_resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        first_resp
            .headers
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. Client retries the exact same tool_result -> blocked LOCALLY without hitting upstream!
    let second = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cont_2"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: hdrs.clone(),
            raw_body: cont_body,
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(second_resp) = second else {
        panic!("expected local 400 circuit-breaker rejection");
    };
    assert_eq!(second_resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        second_resp
            .headers
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "retry must be blocked locally before reaching upstream"
    );
    {
        let usage_logs = logs.usage.lock().unwrap();
        assert_eq!(
            usage_logs.last().and_then(|r| r.final_state.as_deref()),
            Some("tool_continuation_blocked")
        );
    }

    // 3. A second rejected ID opens the session circuit; new user content passes both blocks.
    for (request_id, tool_id, extra, expected_hits, state) in [
        ("req_cont_3", "toolu_denied_2", None, 2, None),
        (
            "req_cont_4",
            "toolu_unseen_3",
            None,
            2,
            Some("tool_continuation_blocked"),
        ),
        (
            "req_cont_5",
            "toolu_unseen_3",
            Some("Stop, do X instead."),
            3,
            None,
        ),
        (
            "req_cont_6",
            "toolu_denied_1",
            Some("Stop, do X instead."),
            4,
            None,
        ),
        (
            "req_cont_7",
            "toolu_unseen_4",
            Some("<system-reminder>todo list</system-reminder>"),
            4,
            Some("tool_continuation_blocked"),
        ),
    ] {
        let mut tail = vec![
            serde_json::json!({ "type": "tool_result", "tool_use_id": tool_id, "content": "ok" }),
        ];
        if let Some(text) = extra {
            tail.push(serde_json::json!({ "type": "text", "text": text }));
        }
        let body = serde_json::json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 1024,
            "tools": [{ "name": "Bash", "input_schema": { "type": "object" } }],
            "messages": [
                { "role": "user", "content": "run ls" },
                { "role": "assistant", "content": [{ "type": "tool_use", "id": tool_id, "name": "Bash", "input": {} }] },
                { "role": "user", "content": tail }
            ]
        });
        runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new(request_id),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: hdrs.clone(),
                raw_body: Bytes::from(body.to_string()),
                api_key: key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            expected_hits,
            "{tool_id} {extra:?}"
        );
        let blocked = logs
            .usage
            .lock()
            .unwrap()
            .last()
            .and_then(|r| r.final_state.clone())
            .filter(|s| s == "tool_continuation_blocked");
        assert_eq!(blocked.as_deref(), state, "{tool_id} {extra:?}");
    }

    // 4. A fresh normal user turn (no trailing `tool_result`) in the SAME session still succeeds!
    let fresh_body = Bytes::from_static(
        br#"{"model":"claude-sonnet-5-5","max_tokens":1024,"messages":[{"role":"user","content":"Never mind, just explain the error."}]}"#,
    );
    let fresh = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_cont_fresh"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: hdrs,
            raw_body: fresh_body,
            api_key: key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(fresh_resp) = fresh else {
        panic!("expected 200 on fresh non-tool user turn");
    };
    assert_eq!(fresh_resp.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 5);
    srv.abort();
}
