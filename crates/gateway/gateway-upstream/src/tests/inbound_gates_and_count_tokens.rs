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
    // `"hello"`: 4 (msg) + ceil(5/3.5)=2 + 3 (reply) = 9
    assert_eq!(
        ct_json["input_tokens"], 9,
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
    assert_eq!(ct_pass_json["input_tokens"], 9);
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
            Some(13),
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
            assert_eq!(body, serde_json::json!({"input_tokens": 13}));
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
        assert_eq!(body, serde_json::json!({"input_tokens": 13}));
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
                        service_fn(move |_req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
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

    let huge_body = Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": "x".repeat(4_200_000) }]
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
