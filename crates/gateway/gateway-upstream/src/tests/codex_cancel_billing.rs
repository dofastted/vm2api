use super::*;
use http_body_util::{BodyExt as _, Full, StreamBody, combinators::BoxBody};
use hyper::server::conn::http1;
use std::collections::HashMap;
use std::time::Instant;
use tokio::net::UnixListener;

enum MockInterruptMode {
    /// Respond 204 to `/internal/v1/interrupt` and emit `response.interrupt.accepted` +
    /// `response.incomplete` with real usage on the active stream.
    DeliverTerminalUsage,
    /// Respond 204 to `/internal/v1/interrupt` but never send a terminal frame (simulates timeout).
    HangAfterAccept,
    /// Advertise `x-tap-interrupt: unavailable` (HTTP-only kernel turn).
    Unavailable,
}

async fn spawn_mock_codex_kernel_uds(
    sock_path: PathBuf,
    mode: MockInterruptMode,
) -> (
    Arc<Mutex<Vec<(String, String)>>>,
    tokio::task::JoinHandle<()>,
) {
    let interrupts: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let interrupts_srv = Arc::clone(&interrupts);
    let active_turns: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mode = Arc::new(mode);
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let interrupts_conn = Arc::clone(&interrupts_srv);
            let active_conn = Arc::clone(&active_turns);
            let mode_conn = Arc::clone(&mode);
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let interrupts_req = Arc::clone(&interrupts_conn);
                    let active_req = Arc::clone(&active_conn);
                    let mode_req = Arc::clone(&mode_conn);
                    async move {
                        let path = req.uri().path().to_owned();
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();

                        if path == "/internal/v1/interrupt" {
                            let parsed: serde_json::Value =
                                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                            let req_id =
                                parsed["request_id"].as_str().unwrap_or_default().to_owned();
                            let resp_id = parsed["response_id"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            interrupts_req
                                .lock()
                                .unwrap()
                                .push((req_id.clone(), resp_id.clone()));
                            let trigger = active_req.lock().unwrap().remove(&req_id);
                            if let Some(tx) = trigger {
                                let _ = tx.send(resp_id);
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::NO_CONTENT)
                                        .body(BoxBody::new(
                                            Full::new(Bytes::new()).map_err(|never| match never {}),
                                        ))
                                        .unwrap(),
                                );
                            }
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::CONFLICT)
                                    .body(BoxBody::new(
                                        Full::new(Bytes::new()).map_err(|never| match never {}),
                                    ))
                                    .unwrap(),
                            );
                        }

                        if path == "/internal/v1/cancel" {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(http::header::CONTENT_TYPE, "application/json")
                                    .body(BoxBody::new(
                                        Full::new(Bytes::from_static(
                                            br#"{"ok":true,"cancelled":true}"#,
                                        ))
                                        .map_err(|never| match never {}),
                                    ))
                                    .unwrap(),
                            );
                        }

                        let parsed: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                        let req_id = parsed["request_id"].as_str().unwrap_or_default().to_owned();
                        let (int_tx, int_rx) = tokio::sync::oneshot::channel::<String>();
                        active_req.lock().unwrap().insert(req_id, int_tx);

                        let (chunk_tx, chunk_rx) = mpsc::channel::<Bytes>(8);
                        let mode_stream = Arc::clone(&mode_req);
                        tokio::spawn(async move {
                            let initial = concat!(
                                "event: response\n",
                                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_uds_http_1\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n",
                                "event: response\n",
                                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hello \"}\n\n",
                                "event: response\n",
                                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"world\"}\n\n",
                            );
                            if chunk_tx
                                .send(Bytes::from_static(initial.as_bytes()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            match *mode_stream {
                                MockInterruptMode::DeliverTerminalUsage => {
                                    if let Ok(resp_id) = int_rx.await {
                                        let tail = format!(
                                            concat!(
                                                "event: response\n",
                                                "data: {{\"type\":\"response.interrupt.accepted\",\"response_id\":\"{id}\"}}\n\n",
                                                "event: response\n",
                                                "data: {{\"type\":\"response.incomplete\",\"response\":{{\"id\":\"{id}\",\"model\":\"gpt-5.4\",\"status\":\"incomplete\",\"incomplete_details\":{{\"reason\":\"interrupted\"}},\"output\":[],\"usage\":{{\"input_tokens\":120,\"input_tokens_details\":{{\"cached_tokens\":20}},\"output_tokens\":45,\"output_tokens_details\":{{\"reasoning_tokens\":10}},\"total_tokens\":165}}}}}}\n\n",
                                            ),
                                            id = resp_id
                                        );
                                        let _ = chunk_tx.send(Bytes::from(tail)).await;
                                    }
                                }
                                MockInterruptMode::HangAfterAccept => {
                                    let _ = int_rx.await;
                                    tokio::time::sleep(Duration::from_secs(30)).await;
                                }
                                MockInterruptMode::Unavailable => {
                                    tokio::time::sleep(Duration::from_secs(30)).await;
                                }
                            }
                        });

                        let stream = futures_util::stream::unfold(chunk_rx, |mut rx| async move {
                            rx.recv()
                                .await
                                .map(|b| (Ok::<Frame<Bytes>, Infallible>(Frame::data(b)), rx))
                        });
                        let tap_hdr = match *mode_req {
                            MockInterruptMode::Unavailable => "unavailable",
                            _ => "websocket",
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(http::header::CONTENT_TYPE, "text/event-stream")
                                .header("x-tap-interrupt", tap_hdr)
                                .body(BoxBody::new(StreamBody::new(stream)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    (interrupts, server)
}

fn codex_uds_runner(
    tmp_dir: &Path,
    sock_path: &Path,
    routing_raw: serde_json::Value,
) -> (
    FailoverRunner,
    Arc<SchedulerEngine>,
    Arc<MockAuthStore>,
    Arc<MockLogSink>,
) {
    let idle_ms = FailoverConfig::default().stream_idle_timeout_ms;
    codex_uds_runner_for_slot(tmp_dir, sock_path, routing_raw, "cvm-cancel-1", idle_ms)
}

/// Same runner for a chosen slot. Stall counts are process-wide per node, so a test that checks
/// them needs a slot of its own.
pub(super) fn codex_uds_runner_for_slot(
    tmp_dir: &Path,
    sock_path: &Path,
    routing_raw: serde_json::Value,
    vm_id: &str,
    stream_idle_timeout_ms: u64,
) -> (
    FailoverRunner,
    Arc<SchedulerEngine>,
    Arc<MockAuthStore>,
    Arc<MockLogSink>,
) {
    codex_uds_runner_for_slots(
        tmp_dir,
        &[(vm_id, sock_path)],
        routing_raw,
        stream_idle_timeout_ms,
    )
}

/// Same runner for several slots, preferred in the given order.
pub(super) fn codex_uds_runner_for_slots(
    tmp_dir: &Path,
    slots: &[(&str, &Path)],
    routing_raw: serde_json::Value,
    stream_idle_timeout_ms: u64,
) -> (
    FailoverRunner,
    Arc<SchedulerEngine>,
    Arc<MockAuthStore>,
    Arc<MockLogSink>,
) {
    let node_key = |vm_id: &str| CompactString::from(format!("codex_vm:{vm_id}"));
    let ranked = || slots.iter().map(|(vm_id, _)| *vm_id).zip(0u16..);
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-codex-cancel"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: ranked()
                .map(|(vm_id, rank)| BackendNodeConfig {
                    node_key: node_key(vm_id),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::from(vm_id),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("plus")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9 - rank,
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
                id: CompactString::const_new("__virtual_codex__"),
                members: ranked()
                    .map(|(vm_id, _)| PoolMemberConfig {
                        node_key: node_key(vm_id),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::from(vm_id),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let mut fleet_inner = MockFleetStore {
        routing_raw,
        ..Default::default()
    };
    for (rank, &(vm_id, sock_path)) in slots.iter().enumerate() {
        fleet_inner.vms.insert(
            vm_id.to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::from(vm_id),
                node_key: node_key(vm_id),
                status: CompactString::const_new("running"),
                dataplane: CompactString::const_new("codex_uds"),
                account_id: Some(if rank == 0 {
                    "workspace-one".into()
                } else {
                    CompactString::from(format!("workspace-{vm_id}"))
                }),
                kernel_socket: Some(sock_path.to_path_buf()),
                schedulable: true,
                ..Default::default()
            }),
        );
    }
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_inner);
    let auth = Arc::new(MockAuthStore::default());
    let logs = Arc::new(MockLogSink::default());
    let api_direct = Arc::new(ApiDirectClient::default());
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp_dir.to_path_buf(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let crag_client = Arc::new(CragUdsClient::new(
        tmp_dir.to_path_buf(),
        Arc::clone(&fleet),
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
    ));
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        auth.clone(),
        Arc::clone(&fleet),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        crag_client,
        api_direct,
        FailoverConfig {
            delivery_mode: SseMode::Realtime,
            max_accounts_per_request: slots.len(),
            max_same_account_retries: 0,
            stream_idle_timeout_ms,
            ..Default::default()
        },
    )
    .with_codex_client(codex_client);

    (runner, engine, auth, logs)
}

pub(super) fn responses_sse_request(request_id: &str) -> UnifiedRequestContext {
    UnifiedRequestContext {
        request_id: CompactString::from(request_id),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello","stream":true}"#),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("ak-codex-cancel"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        },
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: None,
    }
}

#[tokio::test]
async fn codex_uds_continuation_rejects_workspace_swap_before_generation_retry() {
    check_shared_continuation(&[
        (409, "account_generation_mismatch", true),
        (404, "account_not_found", true),
    ])
    .await;
}

#[tokio::test]
async fn codex_uds_continuation_rejects_missing_binding_generation() {
    check_shared_continuation(&[(404, "account_not_found", false)]).await;
}

async fn check_shared_continuation(cases: &[(u16, &'static str, bool)]) {
    use serde_json::{Value, json};
    for &(status, code, with_binding) in cases {
        let root = PathBuf::from("/tmp").join(uuid::Uuid::new_v4().simple().to_string());
        let run = root.join("vms/run");
        std::fs::create_dir_all(&run).unwrap();
        let sock = run.join("codex-shared-kernel.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let posts = Arc::new(Mutex::new(Vec::new()));
        let captured = posts.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let captured = captured.clone();
                let service = service_fn(move |req: Request<Incoming>| {
                    let captured = captured.clone();
                    async move {
                        let accounts = req.uri().path() == "/internal/v1/accounts";
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let mut posts = captured.lock().unwrap();
                        let mut response = Response::builder();
                        let body = if accounts {
                            // The kernel swaps to W2 while the fleet still reports W1.
                            let generation = if with_binding && posts.len() >= 2 {
                                2
                            } else {
                                1
                            };
                            let mut account =
                                json!({"ref":"cvm-cancel-1", "env_generation":generation});
                            if with_binding {
                                account["binding_generation"] = json!(generation);
                            }
                            json!({"accounts":[account]}).to_string()
                        } else {
                            posts.push(serde_json::from_slice::<Value>(&bytes).unwrap());
                            if posts.len() == 1 {
                                response = response.header("content-type", "text/event-stream");
                                let event = json!({"type":"response.completed", "response":{"id":"resp_w1", "status":"completed"}});
                                format!("event: response.completed\ndata: {event}\n\n")
                            } else {
                                response =
                                    response.status(status).header("x-kin-upstream-sent", "0");
                                json!({"error":{"code":code}}).to_string()
                            }
                        };
                        Ok::<_, Infallible>(response.body(Full::new(Bytes::from(body))).unwrap())
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        let (runner, _, _, _) = codex_uds_runner(&root, &sock, json!({}));
        let first = runner
            .execute_unified(responses_sse_request("first"))
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut first) = first else {
            panic!("{first:?}")
        };
        while first.body_rx.recv().await.is_some() {}
        assert!(runner.previous_responses().contains_fresh("resp_w1"));
        for id in ["swap", "already-swapped"] {
            let mut turn = responses_sse_request(id);
            turn.raw_body = Bytes::from_static(br#"{"model":"gpt-5.4","input":"next","previous_response_id":"resp_w1","stream":true}"#);
            let result = runner.execute_unified(turn).await.unwrap();
            let UnifiedExecutionOutcome::Immediate(error) = result else {
                panic!("{result:?}")
            };
            assert_eq!(error.status, StatusCode::BAD_REQUEST);
            assert!(String::from_utf8_lossy(&error.body).contains("previous_response_not_found"));
        }
        let posts = posts.lock().unwrap();
        if with_binding {
            assert_eq!(posts.len(), 2);
            assert_eq!(posts[1]["account"]["env_generation"], 1);
            assert_eq!(posts[1]["account"]["binding_generation"], 1);
            assert!(posts[1]["body"]["input"].to_string().contains("hello"));
        } else {
            assert_eq!(posts.len(), 1);
            assert!(posts[0]["account"].get("binding_generation").is_none());
        }
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// The slot is released before the final usage arrives, so billing has its own signal.
async fn wait_for_usage_row(logs: &MockLogSink, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while logs.usage.lock().unwrap().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn codex_uds_http_sse_disconnect_interrupts_and_bills_terminal_usage() {
    let tmp_dir = std::env::temp_dir().join(format!("codex-cancel-http-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sock_path = tmp_dir.join("codex.sock");
    let (interrupts, server) =
        spawn_mock_codex_kernel_uds(sock_path.clone(), MockInterruptMode::DeliverTerminalUsage)
            .await;

    let (runner, engine, auth, logs) =
        codex_uds_runner(&tmp_dir, &sock_path, serde_json::json!({}));
    let out = runner
        .execute_unified(responses_sse_request("req-http-cancel-usage"))
        .await
        .expect("unified stream ok");
    let UnifiedExecutionOutcome::Stream(mut stream_resp) = out else {
        panic!("expected Stream outcome");
    };

    // Confirm first SSE delta reached the client before disconnecting.
    let first = tokio::time::timeout(Duration::from_secs(2), stream_resp.body_rx.recv())
        .await
        .expect("timed out waiting for first SSE chunk")
        .expect("expected first SSE chunk");
    let first_str = String::from_utf8_lossy(&first);
    assert!(
        first_str.contains("response.output_text.delta"),
        "expected delta frame before disconnect, got: {first_str}"
    );

    // Simulate HTTP SSE client disconnect.
    drop(stream_resp);
    wait_until_zero_leases(&engine, 3000).await;
    wait_for_usage_row(&logs, 3000).await;

    let calls = interrupts.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![(
            "req-http-cancel-usage".to_owned(),
            "resp_uds_http_1".to_owned()
        )],
        "HTTP SSE disconnect must call POST /internal/v1/interrupt with (request_id, response_id)"
    );

    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status, Some(499));
    assert_eq!(usage[0].final_state.as_deref(), Some("cancelled"));
    assert_eq!(usage[0].error_code.as_deref(), Some("client_cancelled"));
    assert_eq!(usage[0].input_tokens, 100);
    assert_eq!(usage[0].cache_read_tokens, 20);
    assert_eq!(usage[0].output_tokens, 45);

    let deltas = auth.deltas.lock().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].tokens_in, 100);
    assert_eq!(deltas[0].cache_read, 20);
    assert_eq!(deltas[0].tokens_out, 45);

    server.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn codex_uds_http_sse_disconnect_timeout_falls_back_without_fabricating_usage() {
    let tmp_dir =
        std::env::temp_dir().join(format!("codex-cancel-timeout-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sock_path = tmp_dir.join("codex.sock");
    let (interrupts, server) =
        spawn_mock_codex_kernel_uds(sock_path.clone(), MockInterruptMode::HangAfterAccept).await;

    let (runner, engine, auth, logs) = codex_uds_runner(
        &tmp_dir,
        &sock_path,
        serde_json::json!({ "failover": { "cancel_drain_timeout_ms": 200 } }),
    );
    let out = runner
        .execute_unified(responses_sse_request("req-http-cancel-timeout"))
        .await
        .expect("unified stream ok");
    let UnifiedExecutionOutcome::Stream(mut stream_resp) = out else {
        panic!("expected Stream outcome");
    };

    let _ = tokio::time::timeout(Duration::from_secs(2), stream_resp.body_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let started = Instant::now();
    drop(stream_resp);
    wait_until_zero_leases(&engine, 2000).await;
    assert_eq!(engine.health().active_leases, 0);
    assert!(
        logs.usage.lock().unwrap().is_empty(),
        "the slot must be free while the final usage is still awaited"
    );
    wait_for_usage_row(&logs, 2000).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "drain must respect cancel_drain_timeout_ms"
    );

    let calls = interrupts.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![(
            "req-http-cancel-timeout".to_owned(),
            "resp_uds_http_1".to_owned()
        )]
    );

    let usage = logs.usage.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status, Some(499));
    assert_eq!(usage[0].final_state.as_deref(), Some("cancelled"));
    assert_eq!(usage[0].input_tokens, 0);
    assert_eq!(usage[0].output_tokens, 0);
    assert!(
        auth.deltas.lock().unwrap().is_empty(),
        "must not fabricate billing when terminal frame never arrives"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn codex_uds_http_sse_disconnect_interrupt_unavailable_returns_fast() {
    let tmp_dir =
        std::env::temp_dir().join(format!("codex-cancel-unavail-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sock_path = tmp_dir.join("codex.sock");
    let (interrupts, server) =
        spawn_mock_codex_kernel_uds(sock_path.clone(), MockInterruptMode::Unavailable).await;

    let (runner, engine, auth, logs) =
        codex_uds_runner(&tmp_dir, &sock_path, serde_json::json!({}));
    let out = runner
        .execute_unified(responses_sse_request("req-http-cancel-unavail"))
        .await
        .expect("unified stream ok");
    let UnifiedExecutionOutcome::Stream(mut stream_resp) = out else {
        panic!("expected Stream outcome");
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), stream_resp.body_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let started = Instant::now();
    drop(stream_resp);
    wait_until_zero_leases(&engine, 1000).await;
    wait_for_usage_row(&logs, 1000).await;
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "unavailable interrupt must not wait for drain timeout"
    );
    assert!(interrupts.lock().unwrap().is_empty());
    assert_eq!(logs.usage.lock().unwrap().len(), 1);
    assert!(auth.deltas.lock().unwrap().is_empty());

    server.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
