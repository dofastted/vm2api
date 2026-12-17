use super::*;
use serde_json::{Value, json};

const SID: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";
const ACCOUNT: &str = "33333333-3333-4333-8333-333333333333";
const SESSION_HEADER: &str = "x-claude-code-session-id";

// The loopback lab either accepts an actual kernel envelope or serves Messages
// directly. Never forward the internal hop token to either HTTP endpoint.
async fn upstream(plane: &str, envelope: &Value) -> String {
    let bridge = std::env::var("CLI_REPLAY_CC_BRIDGE_PORT").ok();
    if let Some(port) = bridge
        .clone()
        .or_else(|| std::env::var("CLI_REPLAY_CC_PORT").ok())
    {
        let port: u16 = port.parse().unwrap();
        let (path, body) = if bridge.is_some() {
            (format!("/{plane}/internal/v1/messages"), envelope)
        } else {
            ("/v1/messages".to_owned(), &envelope["body"])
        };
        return reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(35))
            .build()
            .unwrap()
            .post(format!("http://127.0.0.1:{port}{path}"))
            .header(
                SESSION_HEADER,
                envelope["headers"][SESSION_HEADER].as_str().unwrap(),
            )
            .header("anthropic-version", "2023-06-01")
            .json(body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
    }
    concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"id\":\"msg_test\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":8}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    ).into()
}

async fn run_slot(plane: &'static str, guest: bool) -> Value {
    let id = if guest { "kvm-1" } else { "vm-1" };
    let sock = unique_uds_path(plane);
    let listener = UnixListener::bind(&sock.0).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |request: Request<Incoming>| {
                    let tx = tx.clone();
                    async move {
                        let bytes = request.into_body().collect().await.unwrap().to_bytes();
                        let env: Value = serde_json::from_slice(&bytes).unwrap();
                        let metadata = &env["body"]["metadata"];
                        let uid: Value =
                            serde_json::from_str(metadata["user_id"].as_str().unwrap()).unwrap();
                        assert_eq!(env["headers"][SESSION_HEADER], uid["session_id"]);
                        if env["request_id"] == "cc-terminal-error" {
                            let body = json!({"type":"error","session_id":uid["session_id"],
                                "error":{"type":"invalid_request_error","device_id":uid["device_id"],"account_uuid":uid["account_uuid"]}});
                            let chunks = vec![Ok::<_, Infallible>(Frame::data(Bytes::from(
                                body.to_string(),
                            )))];
                            return Ok(Response::builder()
                                .status(400)
                                .header("content-type", "application/json")
                                .header(SESSION_HEADER, uid["session_id"].as_str().unwrap())
                                .body(StreamBody::new(futures_util::stream::iter(chunks)))
                                .unwrap());
                        }
                        let sse = upstream(plane, &env).await;
                        let mut found = false;
                        let mut wire = format!(
                            "event: response_headers\ndata: {}\n\n",
                            json!({
                                "type":"response_headers", "headers":{"x-device-id":uid["device_id"]}
                            })
                        );
                        for line in sse.lines() {
                            if let Some(data) = line.strip_prefix("data:")
                                && let Ok(mut event) = serde_json::from_str::<Value>(data)
                                && event["type"] == "message_start"
                            {
                                // Bare cli-replay has no metadata echo. Real-kernel runs must
                                // supply the actual observed identity via the lab adapter.
                                if std::env::var_os("CLI_REPLAY_CC_BRIDGE_PORT").is_none() {
                                    event["message"]["metadata"] = metadata.clone();
                                } else {
                                    assert!(event["message"]["metadata"]["user_id"].is_string());
                                }
                                wire.push_str(&format!("data: {event}\n"));
                                found = true;
                            } else {
                                wire.push_str(line);
                                wire.push('\n');
                            }
                        }
                        assert!(found && wire.contains("message_stop"));
                        tx.send(uid.clone()).await.unwrap();
                        let chunks: Vec<_> = wire
                            .as_bytes()
                            .chunks(13)
                            .map(|part| {
                                Ok::<_, Infallible>(Frame::data(Bytes::copy_from_slice(part)))
                            })
                            .collect();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .header("content-type", "text/event-stream")
                                .header(SESSION_HEADER, uid["session_id"].as_str().unwrap())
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
    let token = PathBuf::from("/virtual/cc-test/token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(token.clone(), Arc::from("test"));
    fleet.vms.insert(
        id.into(),
        Arc::new(VmRuntimeRecord {
            vm_id: id.into(),
            node_key: format!("claude_vm:{id}").into(),
            account_id: Some(ACCOUNT.into()),
            dataplane: plane.into(),
            is_kvm: guest,
            kernel_socket: Some(sock.0.clone()),
            worker_token_file: Some(token),
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let engine = claude_vm_engine(id, vec![]);
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let runner = FailoverRunner::new(
        engine.clone(),
        Arc::new(MockAuthStore::default()),
        fleet.clone(),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let mut first = Value::Null;
    for (turn, (session, device, stream, limit)) in [
        (Some(SID), Some(if guest { "b" } else { "a" }), true, 128000),
        (Some(SID), Some("c"), false, 128),
        (Some(OTHER), None, true, 128),
        (None, Some("d"), false, 128000),
        (None, None, true, 128000),
    ]
    .into_iter()
    .enumerate()
    {
        let device = device.map(|v| v.repeat(64));
        let mut uid = json!({});
        let mut headers = HeaderMap::new();
        headers.insert(
            "user-agent",
            HeaderValue::from_static("claude-cli/2.1.337 (external, cli)"),
        );
        if let Some(sid) = session {
            uid["session_id"] = json!(sid);
            headers.insert(SESSION_HEADER, HeaderValue::from_static(sid));
        }
        if let Some(dev) = &device {
            uid["device_id"] = json!(dev);
        }
        if turn < 2 {
            uid["account_uuid"] = json!(OTHER);
        }
        let raw = json!({"model":"claude-sonnet-4-6", "max_tokens":limit, "stream":stream,
            "metadata":{"user_id":uid.to_string()}, "messages":[{"role":"user","content":"hello"}]});
        let mut ctx = sample_unified_ctx(
            &format!("{plane}-{turn}"),
            Bytes::from(raw.to_string()),
            headers,
        );
        ctx.device_id = None;
        let response = runner.execute_unified(ctx).await.unwrap();
        let (headers, msg) = match response {
            UnifiedExecutionOutcome::Stream(resp) if stream => {
                let data = String::from_utf8(collect_rx_bytes(resp.body_rx).await).unwrap();
                assert!(data.contains("message_stop") && !data.contains("response_headers"));
                let event = data
                    .lines()
                    .filter_map(|line| {
                        serde_json::from_str::<Value>(line.strip_prefix("data:")?).ok()
                    })
                    .find(|v| v["type"] == "message_start")
                    .unwrap();
                (resp.headers, event["message"].clone())
            }
            UnifiedExecutionOutcome::Immediate(resp)
                if !stream && resp.status == StatusCode::OK =>
            {
                (
                    resp.headers,
                    serde_json::from_slice::<Value>(&resp.body).unwrap(),
                )
            }
            other => panic!("unexpected response {other:?}"),
        };
        let sent = rx.try_recv().unwrap();
        let received: Value =
            serde_json::from_str(msg["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(received, uid, "{plane} turn {turn}");
        assert_eq!(
            headers.get(SESSION_HEADER).map(|h| h.to_str().unwrap()),
            session
        );
        assert_eq!(
            headers.get("x-device-id").map(|h| h.to_str().unwrap()),
            device.as_deref()
        );
        assert_ne!(sent["session_id"], uid["session_id"]);
        assert_ne!(sent["device_id"], uid["device_id"]);
        assert_eq!(sent["account_uuid"], ACCOUNT);
        if turn == 0 {
            first = sent.clone();
        }
        if turn == 1 {
            assert_eq!(sent, first);
        }
        let prefix = |v: &Value| {
            v.as_str()
                .and_then(|s| s.get(..6))
                .unwrap_or("absent")
                .to_owned()
        };
        eprintln!(
            "{plane}/{id} #{turn} stream={stream} session/device/account {}→{}→{} {}→{}→{} {}→{}→{}",
            prefix(&uid["session_id"]),
            prefix(&sent["session_id"]),
            prefix(&received["session_id"]),
            prefix(&uid["device_id"]),
            prefix(&sent["device_id"]),
            prefix(&received["device_id"]),
            prefix(&uid["account_uuid"]),
            prefix(&sent["account_uuid"]),
            prefix(&received["account_uuid"])
        );
        wait_until_zero_leases(&engine, 1000).await;
        assert_eq!(engine.health().active_leases, 0);
    }
    let mut headers = HeaderMap::new();
    headers.insert(SESSION_HEADER, HeaderValue::from_static(SID));
    headers.insert("x-device-id", HeaderValue::from_static("caller-device"));
    let raw = Bytes::from_static(br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"bad request"}],"max_tokens":128,"stream":false}"#);
    let response = runner
        .execute_unified(sample_unified_ctx("cc-terminal-error", raw, headers))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(error) = response else {
        panic!("expected error JSON")
    };
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.headers[SESSION_HEADER], SID);
    let body: Value = serde_json::from_slice(&error.body).unwrap();
    assert_eq!(body["session_id"], SID);
    assert_eq!(body["error"]["device_id"], "caller-device");
    assert!(body["error"].get("account_uuid").is_none());
    assert!(!body.to_string().contains(ACCOUNT));
    server.abort();
    first
}

#[tokio::test]
async fn cc_identity_cross_slot_uds() {
    let (vm, guest) = tokio::join!(run_slot("crag", false), run_slot("wrap", true));
    assert_ne!(vm["session_id"], guest["session_id"]);
    assert_ne!(vm["device_id"], guest["device_id"]);
    run_slot("shm", false).await;
}
