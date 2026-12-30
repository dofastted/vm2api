use super::fixtures::TempDir;
use super::fixtures::http::gated_sse_body;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use super::fixtures::ws::{
    assert_responses_ws_close_reply, open_warmed_responses_ws, rfc6455_read_server_text,
    rfc6455_write_masked_text,
};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::routing::post;
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::stream;
use gateway_bin::{
    DATAPLANE_NODE_TYPES, GatewayConfig, GatewayHttpState, GatewayRole, HandoverCoordinator,
    WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{
    CacheInvalidator, DbBackend, LogSink, hmac_sha256_hex, resolve_api_key_hash_secret,
};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
    NodeTelemetryUpdate, NodeType, PoolConfig, PoolMemberConfig, Provider, Role,
    TelemetryBatchRequest, TelemetrySource, WeightTierMode,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::fs;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tower::ServiceExt;

#[cfg(unix)]
pub(crate) async fn wired_anthropic_dataplane_e2e_auth_dispatch_quota_and_logs() {
    let Some(pg) = TestPg::open("anthropic_e2e").await else {
        return;
    };
    let tmp = TempDir::new("anthropic-e2e");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"compatibility":{"blocked_clients":{"openclaw":true}}}"#,
    )
    .unwrap();

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);
    let future_reset = ((engine.now_ms() / 1000) + 3600).to_string();

    // 1. Real local mock Anthropic SSE upstream server
    let reset_for_srv = future_reset.clone();
    let mock_upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let reset_val = reset_for_srv.clone();
            async move {
                let events = vec![
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_e2e_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":120,\"output_tokens\":0}}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello from rust dataplane\"}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )),
                ];
                let mut resp = axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .header("anthropic-ratelimit-unified-5h-utilization", "0.64")
                    .header("anthropic-ratelimit-unified-5h-reset", reset_val)
                    .body(Body::from_stream(stream::iter(events)))
                    .unwrap();
                resp.headers_mut()
                    .insert("request-id", HeaderValue::from_static("req_up_e2e_1"));
                resp
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_task = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    // 2. Open fully wired Phase 1 runtime & seed PostgreSQL
    let raw_key = "sk-e2e-live-key-001";
    let token = "tok_e2e_secret".to_owned();
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        scheduler_token_file: data_dir.join("run").join("scheduler.token"),
        internal_token: token.clone(),
        // These tests push their own snapshots. The minimal schema cannot feed the Rust topology controller.
        external_topology: true,
        ..Default::default()
    };

    seed_e2e_pg(&pg.pool, raw_key, &format!("http://{up_addr}")).await;
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .expect("refresh api endpoints");
    wired.store.risk.refresh_all().await.expect("refresh risk");

    // 3. Bootstrap SchedulerEngine with `api_endpoint:ep1`
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-e2e"),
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
                weight_tier: 9,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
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

    // 4. Dispatch real `POST /v1/messages` through `gateway-bin`
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(handover, Some(wired.dataplane.clone()));
    let app = build_gateway_router(state);

    let req_body = r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"say hi"}]}"#;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header("x-request-id", "req_e2e_native_001")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(req_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-request-id"], "req_e2e_native_001");
    let ingress = resp.headers()["x-kin-ingress-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(ingress, "req_e2e_native_001");
    let sse_text = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        sse_text.contains("hello from rust dataplane"),
        "expected SSE delta text, got: {sse_text}"
    );
    assert!(sse_text.contains("message_stop"));

    // Allow stream background task to settle lease + enqueue log + billing delta
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(engine.health().active_leases, 0, "zero ghost leases");

    // 5. Verify live DataPlane passive quota write-back AND single-writer protection
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("api_endpoint:ep1"),
                quota_util_5h_pct: Some(5.0),
                ..Default::default()
            }],
        },
    );
    let live = engine.live_snapshot();
    let ep1 = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "api_endpoint:ep1")
        .unwrap();
    assert!(
        (ep1.quota_util_5h_pct - 64.0).abs() < 0.01,
        "expected 64.0% from DataPlane passive header, got {}",
        ep1.quota_util_5h_pct
    );

    // 6. Drain LogSink & Billing -> verify PostgreSQL persistence
    wired.stop_background_jobs();
    let _ = wired.store.auth.drain_billing().await.unwrap();
    let _ = wired
        .store
        .logs
        .drain(Duration::from_secs(5))
        .await
        .unwrap();

    let (usage_count, total_cost, actual_cost, price_source, key_requests, key_quota_used): (
        i64,
        f64,
        f64,
        Option<String>,
        i64,
        f64,
    ) = {
        let client = pg.pool.get().await.unwrap();
        let urow = client
            .query_one(
                "SELECT COUNT(*), COALESCE(SUM(total_cost), 0.0::DOUBLE PRECISION), COALESCE(SUM(actual_cost), 0.0::DOUBLE PRECISION), MAX(price_source) FROM usage_logs WHERE request_id = $1",
                &[&ingress],
            )
            .await
            .unwrap();
        let krow = client
            .query_one(
                "SELECT requests, quota_used FROM api_keys WHERE id = 'ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        (
            urow.get(0),
            urow.get(1),
            urow.get(2),
            urow.get(3),
            krow.get(0),
            krow.get(1),
        )
    };
    assert_eq!(usage_count, 1, "usage_logs must persist 1 row");
    assert!(
        total_cost > 0.0 && actual_cost > 0.0,
        "usage_logs must persist non-zero USD costs, got total={total_cost} actual={actual_cost}"
    );
    assert_eq!(price_source.as_deref(), Some("builtin"));
    assert!(key_requests >= 1, "api_keys.requests must be incremented");
    assert!(
        key_quota_used > 0.0,
        "api_keys.quota_used must reflect non-zero USD spend, got {key_quota_used}"
    );

    up_task.abort();
    drop(wired);
    pg.cleanup().await;
}

#[cfg(unix)]
async fn check_endpoint_protocols(base: &str, master: &str, pg: &TestPg) {
    let client = reqwest::Client::new();
    let endpoints = format!("{base}/api/panel/api-endpoints");
    let send = async |method, url: &str, body: Value| {
        let response = client
            .request(method, url)
            .bearer_auth(master)
            .json(&body)
            .send()
            .await
            .unwrap();
        (response.status(), response.json::<Value>().await.unwrap())
    };
    let url = "http://127.0.0.1:1";
    let (status, created) = send(
        Method::POST,
        &endpoints,
        json!({"base_url": url, "protocol": "openai", "name": "original"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["item"]["id"].as_str().unwrap();
    let endpoint = format!("{endpoints}/{id}");
    let invalid = "openai_responses";
    for (method, path) in [
        (Method::POST, &endpoints),
        (Method::PATCH, &endpoint),
        (Method::POST, &format!("{endpoints}/fetch-models")),
    ] {
        let request = json!({"base_url": url, "protocol": invalid, "name": "changed"});
        let (status, body) = send(method, path, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(body["error"]["code"], "invalid_protocol", "{path}");
        let message = body["error"]["message"].as_str().unwrap();
        for value in [invalid, "anthropic", "openai", "gemini"] {
            assert!(message.contains(value), "{path}: {message}");
        }
    }
    let db = pg.pool.get().await.unwrap();
    let row = db
        .query_one("SELECT name, protocol FROM api_endpoints", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>("name"), "original");
    assert_eq!(row.get::<_, &str>("protocol"), "openai");

    // A restored value must not block a patch that omits protocol.
    db.execute(
        "UPDATE api_endpoints SET protocol = 'legacy' WHERE id = $1",
        &[&id],
    )
    .await
    .unwrap();
    for (patch, expected) in [
        (json!({"base_url": url}), "anthropic"),
        (json!({"protocol":"anthropic"}), "anthropic"),
        (json!({"protocol":"gemini"}), "gemini"),
        (json!({"protocol":"claude"}), "anthropic"),
        (json!({"protocol":" Google "}), "gemini"),
        (json!({"protocol":" "}), "anthropic"),
        (json!({"kind":"openai", "protocol":invalid}), "openai"),
    ] {
        let (status, body) = send(Method::PATCH, &endpoint, patch).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["item"]["protocol"], expected);
    }
}

/// An account behind an IPv6 exit: the usage query, the model sync and the reset-card query dial
/// the exit while the pool allows IPv6, and never while it does not.
#[cfg(unix)]
async fn check_ipv6_exit_reads(base: &str, master: &str, root: &std::path::Path) {
    let exit = TcpListener::bind("[::1]:0").await.unwrap();
    let port = exit.local_addr().unwrap().port();
    let dials = Arc::new(AtomicUsize::new(0));
    let seen = dials.clone();
    // Counts the dial, then hangs up: nothing leaves this host.
    let exit = tokio::spawn(async move {
        while let Ok((stream, _)) = exit.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });

    let id = "vm-61";
    let scopes = json!(["user:inference", "user:profile"]);
    let home = root.join("vms").join(id).join("cli-home/.claude");
    fs::create_dir_all(&home).unwrap();
    let credentials = json!({ "claudeAiOauth": {
        "accessToken": uuid::Uuid::new_v4().to_string(),
        "expiresAt": 4_102_444_800_000_i64,
        "scopes": &scopes,
    }});
    fs::write(home.join("credentials.json"), credentials.to_string()).unwrap();
    let record = json!({
        "id": id,
        "credential_mode": "oauth",
        "claude": { "has_access": true, "scopes": &scopes },
        "proxy": { "id": "px-61", "scheme": "socks5", "host": "::1", "port": port },
    });
    fs::write(
        root.join("vms").join(format!("{id}.json")),
        record.to_string(),
    )
    .unwrap();

    let client = reqwest::Client::new();
    // `(path, status, whether the exit was dialled)` of each read.
    let read_all = async || {
        let mut out = Vec::new();
        for path in [
            format!("vms/{id}/usage/query"),
            "model-policy/sync-worker".to_owned(),
            format!("vms/{id}/claude-reset/query"),
        ] {
            let before = dials.load(Ordering::SeqCst);
            let status = client
                .post(format!("{base}/api/panel/{path}"))
                .bearer_auth(master)
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16();
            out.push((path, status, dials.load(Ordering::SeqCst) > before));
        }
        out
    };
    let expected = |dialled: bool| -> Vec<(String, u16, bool)> {
        vec![
            (format!("vms/{id}/usage/query"), 502, dialled),
            ("model-policy/sync-worker".to_owned(), 502, dialled),
            (format!("vms/{id}/claude-reset/query"), 503, dialled),
        ]
    };
    assert_eq!(read_all().await, expected(false), "IPv6 off");
    let saved = client
        .put(format!("{base}/api/panel/proxies/config"))
        .bearer_auth(master)
        .json(&json!({ "ipv6_enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(read_all().await, expected(true), "IPv6 on");
    exit.abort();
}

#[cfg(unix)]
pub(crate) async fn real_kin_gateway_binary_bluegreen_signals() {
    let tmp = TempDir::new("real-bin");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    // Explicit `VM2API_DB_DRIVER=sqlite` must fail closed with clear v2.0.0 removal error.
    let sqlite_reject = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
        .env("VM2API_DB_DRIVER", "sqlite")
        .env("KIN_PROJECT_ROOT", &tmp.path)
        .env("KIN_DATA_DIR", &data_dir)
        .output()
        .await
        .expect("run kin-gateway with sqlite driver");
    assert!(
        !sqlite_reject.status.success(),
        "kin-gateway must exit non-zero when VM2API_DB_DRIVER=sqlite"
    );
    let reject_stderr = String::from_utf8_lossy(&sqlite_reject.stderr);
    assert!(
        reject_stderr.contains("SQLite") && reject_stderr.contains("v2.0.0"),
        "expected stderr to explain SQLite removal in v2.0.0, got: {reject_stderr}"
    );

    // A setting that asks for Node is refused before the port is bound.
    let node_reject = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
        .env("KIN_CONTROL_PLANE", "node")
        .env("KIN_PROJECT_ROOT", &tmp.path)
        .env("KIN_DATA_DIR", &data_dir)
        .output()
        .await
        .expect("run kin-gateway with a Node setting");
    assert_eq!(node_reject.status.code(), Some(78));
    let reject_stderr = String::from_utf8_lossy(&node_reject.stderr);
    assert!(
        reject_stderr.contains("KIN_CONTROL_PLANE=node"),
        "expected the setting to be named, got: {reject_stderr}"
    );

    // The signal walk-through below boots the whole gateway, which needs PostgreSQL.
    let Some(pg) = TestPg::open("real_bin").await else {
        return;
    };

    // Reserve a free port for kin-gateway
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_port = probe.local_addr().unwrap().port();
    drop(probe);

    let token = "tok_real_bin_123";

    let master = uuid::Uuid::new_v4().to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
        .kill_on_drop(true)
        .env("VM2API_API_KEY", &master)
        .env("HOST", "127.0.0.1")
        .env("PORT", gw_port.to_string())
        .env("KIN_PROJECT_ROOT", &tmp.path)
        .env("KIN_DATA_DIR", &data_dir)
        .env("VM2API_DATABASE_URL", &pg.url)
        .env("KIN_SCHEDULER_TOKEN", token)
        .env("KIN_STANDBY", "1")
        .env("KIN_SHUTDOWN_DRAIN_TIMEOUT_MS", "2000")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kin-gateway binary");

    let pid = child.id().expect("child pid") as libc::pid_t;
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();

    // Wait for `vm2api-started` and `standby-warm`
    let mut saw_started = false;
    let mut saw_warm = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(saw_started && saw_warm) {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(rem, lines.next_line())
            .await
            .expect("timed out waiting for startup events")
            .unwrap()
            .expect("stdout EOF before startup");
        if line.contains(r#""event":"vm2api-started""#) {
            saw_started = true;
        }
        if line.contains(r#""event":"standby-warm""#) {
            saw_warm = true;
        }
    }

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{gw_port}");

    // Standby `/healthz` reports `role="standby"`
    let h1: Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h1["role"], "standby");

    // Send SIGUSR2 -> activate standby -> leader
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGUSR2), 0);
    }
    let mut saw_activated = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_activated {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(rem, lines.next_line())
            .await
            .expect("timed out waiting for standby-activated")
            .unwrap()
            .unwrap();
        if line.contains(r#""event":"standby-activated""#) {
            saw_activated = true;
        }
    }

    let h2: Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h2["ok"], true);
    assert!(h2.get("role").is_none());

    check_endpoint_protocols(&base, &master, &pg).await;
    check_ipv6_exit_reads(&base, &master, &tmp.path).await;

    // Telemetry short-circuit works
    let t_resp: Value = client
        .post(format!(
            "{base}/api/claude_code/organizations/metrics_enabled"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t_resp["metrics_logging_enabled"], true);

    // The internal token is published for local tools.
    let token_file = data_dir.join("run").join("scheduler.token");
    assert_eq!(std::fs::read_to_string(token_file).unwrap(), token);

    // Send SIGUSR1 -> handover-jobs-stopped + handover-released + role=draining
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGUSR1), 0);
    }
    let mut saw_stopped = false;
    let mut saw_released = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_stopped && saw_released) {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(rem, lines.next_line())
            .await
            .expect("timed out waiting for SIGUSR1 handover events")
            .unwrap()
            .unwrap();
        if line.contains(r#""event":"handover-jobs-stopped""#) {
            saw_stopped = true;
        }
        if line.contains(r#""event":"handover-released","ok":true"#) {
            saw_released = true;
        }
    }

    let h3: Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h3["role"], "draining");

    // Send SIGTERM -> graceful exit 0
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGTERM), 0);
    }
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("timed out waiting for SIGTERM exit")
        .unwrap();
    assert!(status.success(), "expected clean exit 0, got {status:?}");

    pg.cleanup().await;
}

#[cfg(unix)]
pub(crate) async fn anthropic_dataplane_enforces_inbound_gates_quota_and_streaming_concurrency() {
    let Some(pg) = TestPg::open("anthropic_gate").await else {
        return;
    };
    let tmp = TempDir::new("anthropic-gates");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"compatibility":{"blocked_clients":{"openclaw":true}}}"#,
    )
    .unwrap();

    // Mock upstream with a gate channel so test can hold stream #1 open while checking concurrency + inflight!
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let mock_upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let rx = release_rx.clone();
            async move {
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream"),
                    )],
                    gated_sse_body(rx),
                )
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_task = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);

    let raw_key = "sk-e2e-conc-key";
    let disabled_key = "sk-e2e-disabled-key";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        external_topology: true,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_key, &format!("http://{up_addr}")).await;
    let secret = resolve_api_key_hash_secret(None);
    let disabled_hash = hmac_sha256_hex(secret.as_bytes(), disabled_key.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "UPDATE api_keys SET max_concurrency = 1 WHERE id = 'ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, group_id) VALUES ('ak_disabled', 'dis', 'sk-dis-redacted', $1, 'disabled', 2, 1)",
                &[&disabled_hash],
            )
            .await
            .unwrap();
    }
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    bootstrap_gates(&engine);

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(Arc::clone(&handover), Some(wired.dataplane.clone()));
    let app = build_gateway_router(state);

    // 1. Disabled API key -> 403 api_key_disabled
    let dis_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", disabled_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dis_resp.status(), StatusCode::FORBIDDEN);

    // 2. Blocked client (OpenClaw tool) -> 403 client_blocked
    let blk_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":16,"tools":[{"name":"mcp__openclaw__exec"}],"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blk_resp.status(), StatusCode::FORBIDDEN);
    let blk_json: Value =
        serde_json::from_slice(&blk_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(blk_json["error"]["code"], "client_blocked");

    // 3. Open streaming request #1 (max_concurrency=1) -> holds both InflightGuard AND ConcurrencyPermit
    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header("x-forwarded-for", "203.0.113.9, 10.0.0.1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"stream1"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(
        handover.in_flight_count(),
        1,
        "InflightGuard must remain held while SSE stream is open"
    );

    // 4. Concurrent request #2 on same key (max_concurrency=1) -> 429 concurrency_limit_exceeded
    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"stream2"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::TOO_MANY_REQUESTS);
    let r2_json: Value =
        serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(r2_json["error"]["code"], "concurrency_limit_exceeded");

    // 5. Release stream #1 and consume body -> both InflightGuard and ConcurrencyPermit drop cleanly
    let _ = release_tx.send(true);
    let body1 = resp1.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body1).contains("message_stop"));
    // EOF goes out before billing; the stream task keeps the guard until its writes finish.
    tokio::time::timeout(Duration::from_secs(5), async {
        while handover.in_flight_count() != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("InflightGuard must release after SSE EOF");

    // 6. Request #3 now succeeds cleanly because ConcurrencyPermit was released
    let resp3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"stream3"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);
    let _ = resp3.into_body().collect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while handover.in_flight_count() != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("InflightGuard must release after SSE EOF");

    wired.stop_background_jobs();
    up_task.abort();
    drop(wired);
    pg.cleanup().await;
}

#[cfg(unix)]
pub(super) fn bootstrap_gates(engine: &SchedulerEngine) {
    bootstrap_capacity(engine, None);
}

pub(super) fn bootstrap_capacity(engine: &SchedulerEngine, per_node: Option<u32>) {
    let mut setup = BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gates"),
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
                weight_tier: 9,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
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
    };
    if let Some(cap) = per_node {
        let cfg = &mut setup.config_snapshot;
        cfg.nodes[0].capacity.max_concurrency = cap;
        let mut second = cfg.nodes[0].clone();
        second.node_id = "ep2".into();
        second.node_key = "api_endpoint:ep2".into();
        second.weight_tier = 4;
        cfg.nodes[0].supported_models = vec!["claude-sonnet-4-6".into()];
        let mut member = cfg.pools[0].members[0].clone();
        member.node_id = second.node_id.clone();
        member.node_key = second.node_key.clone();
        member.member_order = 2;
        cfg.nodes.push(second);
        cfg.pools[0].members.push(member);
    }
    engine.bootstrap(setup);
}

#[cfg(unix)]
pub(crate) async fn wave4_usd_quota_sync_flush_pool_whitelist_allowed_models_and_internal_frame_strip()
 {
    let Some(pg) = TestPg::open("wave4_e2e").await else {
        return;
    };
    let tmp = TempDir::new("wave4-e2e");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"compatibility":{"blocked_clients":{"openclaw":true}}}"#,
    )
    .unwrap();

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_srv = Arc::clone(&upstream_hits);
    let mock_upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let hits = Arc::clone(&hits_for_srv);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let events = vec![
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_w4_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":120,\"output_tokens\":0}}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"wave4 ok\"}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: kin_provider_result\ndata: {\"type\":\"kin_provider_result\",\"ok\":true,\"secret_internal\":true}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n",
                    )),
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )),
                ];
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream"),
                    )],
                    Body::from_stream(stream::iter(events)),
                )
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_task = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);

    let raw_key = "sk-e2e-wave4-key";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        external_topology: true,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_key, &format!("http://{up_addr}")).await;
    // Configure tight USD quota ($0.0005 < 120 in + 42 out Sonnet cost $0.00099) & allowed_models
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "UPDATE api_keys SET quota = 0.0005, quota_used = 0.0, allowed_models = '[\"claude-sonnet-4-6\"]' WHERE id = 'ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
    }
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");
    // Stop periodic billing flusher so PostgreSQL update can ONLY happen via force_sync_flush!
    wired.stop_background_jobs();
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-wave4"),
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
                weight_tier: 9,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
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

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(Arc::clone(&handover), Some(wired.dataplane.clone()));
    let app = build_gateway_router(state);

    // 1. P1-3: disallowed model is rejected by SchedulerEngine before touching upstream
    let disallowed_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-opus-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"blocked model"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !disallowed_resp.status().is_success(),
        "disallowed model must be rejected, got {}",
        disallowed_resp.status()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

    // 2. P1-3 + P0-2 + P0-1: spoofed `x-vm2api-pool` header is ignored (routes to bound `__virtual_claude__`),
    //    internal `kin_provider_result` frame is stripped, and USD spend hits quota -> immediate sync flush!
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header("x-vm2api-pool", "spoofed_unauthorized_pool")
                .header("x-request-id", "req_e2e_wave4_001")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"bill me"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let sse_text = String::from_utf8(
        ok_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_text.contains("wave4 ok"));
    assert!(
        !sse_text.contains("kin_provider_result") && !sse_text.contains("secret_internal"),
        "internal SSE frames must be stripped before downstream client, got: {sse_text}"
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);

    // Allow background stream pump to finish synchronous flush (periodic flusher is stopped!)
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(engine.health().active_leases, 0);

    // Verify immediate PostgreSQL persistence WITHOUT calling `drain_billing()`!
    let persisted_quota_used: f64 = {
        let client = pg.pool.get().await.unwrap();
        client
            .query_one("SELECT quota_used FROM api_keys WHERE id = 'ak_e2e_1'", &[])
            .await
            .unwrap()
            .get(0)
    };
    assert!(
        persisted_quota_used > 0.0005,
        "force_sync_flush must persist USD quota_used > 0.0005 immediately, got {persisted_quota_used}"
    );

    // 3. P0-1: immediately subsequent request is blocked 429 quota_exhausted (cache invalidated, zero oversell)
    let exhausted_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"should reject"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exhausted_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let exh_json: Value = serde_json::from_slice(
        &exhausted_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(exh_json["error"]["code"], "quota_exhausted");
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        1,
        "exhausted key must not hit upstream"
    );

    up_task.abort();
    drop(wired);
    pg.cleanup().await;
}

#[cfg(unix)]
pub(crate) async fn wave3_unified_zstd_responses_cross_proto_chat_gemini_count_tokens_and_redaction_e2e()
 {
    use scheduler_proto::ModelFamily;

    let Some(pg) = TestPg::open("wave3_unified").await else {
        return;
    };
    let tmp = TempDir::new("wave3-unified");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"compatibility":{"count_tokens":true,"count_tokens_mode":"calibrated"},"redaction":{"enabled":true,"custom_rules":[{"label":"tok","mode":"literal","pattern":"SECRET_TOKEN_XYZ999"}]}}"#,
    )
    .unwrap();

    // 1. Real UDS mock `kin-codex-kernel` on `data/run/codex-kernel.sock`
    let codex_sock = run_dir.join("codex-kernel.sock");
    // Implicit WS replay verifies the previous turn's account against the live VM inventory.
    let vms = tmp.path.join("vms");
    fs::create_dir_all(&vms).unwrap();
    fs::write(
        vms.join("cvm1.json"),
        json!({
            "id": "cvm1", "account_type": "codex", "status": "running", "schedulable": true,
            "kernel_socket": &codex_sock, "codex": {"chatgpt_account_id": "acct-wave3"}
        })
        .to_string(),
    )
    .unwrap();
    let codex_captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let codex_cap_srv = Arc::clone(&codex_captured);
    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();
    let codex_uds_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/codex/responses",
            post(move |body: Bytes| {
                let cap = Arc::clone(&codex_cap_srv);
                async move {
                    let env_json: Value = serde_json::from_slice(&body).unwrap();
                    let echoed_in = env_json["body"]["input"][0]["content"][0]["text"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    cap.lock().unwrap().push(env_json);
                    let reply_txt = format!("Echoed {echoed_in}");
                    let delta_ev = json!({
                        "type": "response.output_text.delta",
                        "output_index": 0,
                        "content_index": 0,
                        "delta": reply_txt,
                    });
                    let done_ev = json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_codex_u1",
                            "model": "gpt-5.4",
                            "status": "completed",
                            "output": [{
                                "type": "message",
                                "role": "assistant",
                                "content": [{ "type": "output_text", "text": reply_txt }]
                            }],
                            "usage": { "input_tokens": 30, "output_tokens": 8 }
                        }
                    });
                    let sse = format!(
                        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_codex_u1\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}}}\n\nevent: response.output_text.delta\ndata: {delta_ev}\n\nevent: response.completed\ndata: {done_ev}\n\n"
                    );
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream"), ("x-request-id", "provider-u1")],
                        Body::from(sse),
                    )
                }
            }),
        );
        while let Ok((stream, _)) = codex_listener.accept().await {
            let svc = app.clone();
            tokio::spawn(async move {
                let _ = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection(
                    TokioIo::new(stream),
                    hyper_util::service::TowerToHyperService::new(svc),
                )
                .await;
            });
        }
    });

    // 2. Real UDS mock `CRAGGemini` on `data/run/craggemini.sock`
    let gemini_sock = run_dir.join("craggemini.sock");
    let gemini_captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let gemini_cap_srv = Arc::clone(&gemini_captured);
    let gemini_listener = tokio::net::UnixListener::bind(&gemini_sock).unwrap();
    let gemini_uds_task = tokio::spawn(async move {
        let gem_handler = move |body: Bytes| {
            let cap = Arc::clone(&gemini_cap_srv);
            async move {
                let env_json: Value = serde_json::from_slice(&body).unwrap();
                cap.lock().unwrap().push(env_json);
                let sse = concat!(
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Gemini reply clean\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":25,\"candidatesTokenCount\":6,\"totalTokenCount\":31}}\n\n",
                );
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream"),
                    )],
                    Body::from(sse),
                )
            }
        };
        let app = Router::new()
            .route("/internal/v1/messages", post(gem_handler.clone()))
            .route("/internal/v1/accounts/{id}/messages", post(gem_handler));
        while let Ok((stream, _)) = gemini_listener.accept().await {
            let svc = app.clone();
            tokio::spawn(async move {
                let _ = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection(
                    TokioIo::new(stream),
                    hyper_util::service::TowerToHyperService::new(svc),
                )
                .await;
            });
        }
    });

    // 3. Real HTTP mock Anthropic upstream for cross-protocol `OpenAI Chat -> Anthropic` + `count_tokens`
    let ant_ct_hits = Arc::new(AtomicUsize::new(0));
    let ant_ct_hits_srv = Arc::clone(&ant_ct_hits);
    let mock_anthropic = Router::new()
        .route(
            "/v1/messages",
            post(|| async move {
                let sse = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_xproto_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":20,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Cross-proto Claude answer\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                );
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream"),
                    )],
                    Body::from(sse),
                )
            }),
        )
        .route(
            "/v1/messages/count_tokens",
            post(move || {
                let hits = Arc::clone(&ant_ct_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        [(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        )],
                        Body::from(r#"{"input_tokens":4242}"#),
                    )
                }
            }),
        );
    let ant_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ant_addr = ant_listener.local_addr().unwrap();
    let ant_task = tokio::spawn(async move {
        let _ = axum::serve(ant_listener, mock_anthropic).await;
    });

    // 4. Wire full runtime & bootstrap SchedulerEngine with Claude, Codex, and Gemini pools
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);

    let raw_key = "sk-wave3-unified-key";
    let cfg = GatewayConfig {
        redis_state_url: std::env::var("VM2API_TEST_REDIS_STATE_URL")
            .ok()
            .filter(|url| url.starts_with("redis://127.0.0.1:")),
        redis_key_prefix: format!("{}:", pg.schema),
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        external_topology: true,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_key, &format!("http://{ant_addr}")).await;
    // Remove strict single-pool binding so the key can route across Claude, Codex, and Gemini virtual pools
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "DELETE FROM api_key_pool_bindings WHERE api_key_id = 'ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
    }
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wave3 runtime");
    // Clear cached API key after unbinding pool
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("test"));
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-wave3"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            gemini_turn_bindings: [(
                "gemini_env:genv1".into(),
                scheduler_proto::GeminiTurnBinding {
                    credential_generation: None,
                    api_key: false,
                    resources: vec!["a".repeat(64)],
                },
            )]
            .into(),
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep1"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep1"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm1"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm1"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv1"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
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
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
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
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("codex_vm:cvm1"),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::const_new("cvm1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv1"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    super::fixtures::seed_gemini_model_test(&engine, "gemini_env:genv1", "gemini-2.5-pro");
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(Arc::clone(&handover), Some(wired.dataplane.clone()));
    let app = build_gateway_router(state.clone());

    // A) `zstd`-compressed `POST /v1/responses` + NativeRedactor scrub + SseRedactionRestorer restore!
    // A short tool-free request would be an ephemeral probe and skip sticky writes.
    let raw_responses_json = r#"{"model":"gpt-5.4","stream":true,"tools":[{"type":"function","name":"status"}],"instructions":"Follow repo rules","input":"Check SECRET_TOKEN_XYZ999 status"}"#;
    let zstd_compressed = zstd::stream::encode_all(raw_responses_json.as_bytes(), 1).unwrap();
    let (_, mut scheduler_events) = engine.subscribe_events(None).unwrap();
    let z_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_ENCODING, "zstd")
                .header("x-request-id", "gateway-u1")
                .header("x-client-request-id", "client-u1")
                .header("x-machine-id", "machine-u1")
                .header("x-device-id", "device-u1")
                .header("session_id", "session-u1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(zstd_compressed))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(z_resp.status(), StatusCode::OK);
    assert_eq!(z_resp.headers()["x-request-id"], "gateway-u1");
    let z_id = z_resp.headers()["x-kin-ingress-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(z_id, "gateway-u1");
    let z_sse = String::from_utf8(
        z_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    // #22 Iron Law 1: `/v1/responses` MUST NEVER emit `data: [DONE]`!
    assert!(
        !z_sse.contains("[DONE]"),
        "Responses SSE must NEVER emit [DONE]: {z_sse}"
    );
    // Secret placeholder was restored in SSE output!
    assert!(
        z_sse.contains("Echoed Check SECRET_TOKEN_XYZ999 status"),
        "expected SseRedactionRestorer to restore secret in stream, got: {z_sse}"
    );
    assert!(!z_sse.contains("KIN_REDACT"));
    // Verify upstream Codex kernel never saw raw `SECRET_TOKEN_XYZ999`!
    {
        let caps = codex_captured.lock().unwrap();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0]["request_id"], z_id);
        assert_eq!(caps[0]["headers"]["x-client-request-id"], "client-u1");
        let raw_cap = caps[0].to_string();
        assert!(
            !raw_cap.contains("SECRET_TOKEN_XYZ999") && raw_cap.contains("[[KIN_REDACT_0001]]"),
            "upstream Codex kernel must only see redacted placeholder: {raw_cap}"
        );
    }

    // An installation sent on one WS turn must not be inherited by the next turn.
    let (ws_task, mut socket, _) = open_warmed_responses_ws(state, raw_key).await;
    let installation = "11111111-2222-4333-8444-555555555555";
    for metadata in [json!({"x-codex-installation-id": installation}), json!({})] {
        let frame = json!({
            "type": "response.create",
            "response": { "model": "gpt-5.4", "input": "Check status", "client_metadata": metadata }
        });
        rfc6455_write_masked_text(&mut socket, &frame.to_string()).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event: Value =
                    serde_json::from_str(&rfc6455_read_server_text(&mut socket).await).unwrap();
                assert_ne!(event["type"], "error", "WS metadata turn failed: {event}");
                if event["type"] == "response.completed" {
                    break;
                }
            }
        })
        .await
        .expect("WS response.completed");
    }
    assert_responses_ws_close_reply(socket).await;
    ws_task.abort();

    // B) Cross-protocol `POST /v1/chat/completions` -> Claude `claude-sonnet-4-6`!
    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","stream":true,"messages":[{"role":"user","content":"hello cross proto"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    let chat_sse = String::from_utf8(
        chat_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(chat_sse.contains("Cross-proto Claude answer"));
    assert!(
        chat_sse.contains("data: [DONE]\n\n"),
        "OpenAI Chat SSE must end with data: [DONE]: {chat_sse}"
    );

    // C) Gemini `:streamGenerateContent?alt=sse` vs JSON Array stream (no `alt=sse`) + WAF v2 scrub
    //    (including `#41` P1-4 variant omitting `"for Claude"`!)
    // A short probe has no turn lease. Exercise a real, stable session across both attempts.
    let gem_session = "wave3-lease-session";
    let gem_body = r#"{"systemInstruction":{"parts":[{"text":"You are Claude Code, Anthropic's official CLI.\nAlways write clean Rust."}]},"contents":[{"role":"user","parts":[{"text":"Explain how a Rust gateway can route this streaming request to the same conversation."}]}]}"#;
    if cfg.redis_state_url.is_some() {
        use gateway_platform::gemini_native::derive_scoped_gemini_conversation_id;
        use gateway_store::TurnLeaseOp;
        use sha2::{Digest, Sha256};
        let cache = &wired.store.cache;
        let conversation = derive_scoped_gemini_conversation_id(
            None,
            Some("__virtual_gemini__"),
            Some("ak_e2e_1"),
            "",
            gem_session,
        );
        let keys = [format!("{:x}", Sha256::digest(conversation.as_bytes()))];
        let ttl = Duration::from_secs(30);
        assert_eq!(
            cache
                .gemini_turn_lease(TurnLeaseOp::Claim, &keys, "peer", ttl)
                .await,
            Some(true)
        );
        let busy = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
                    .header("x-request-id", "duplicate-caller-id")
                    .header("x-session-id", gem_session)
                    .header("x-goog-api-key", raw_key)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(gem_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(gemini_captured.lock().unwrap().is_empty());
        assert_eq!(
            cache
                .gemini_turn_lease(TurnLeaseOp::Release, &keys, "peer", ttl)
                .await,
            Some(true)
        );
    }
    let gem_sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
                .header("x-request-id", "duplicate-caller-id")
                .header("x-session-id", gem_session)
                .header("x-goog-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(gem_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_sse_resp.status(), StatusCode::OK);
    assert_eq!(
        gem_sse_resp.headers()["x-request-id"],
        "duplicate-caller-id"
    );
    let first_id = gem_sse_resp.headers()["x-kin-ingress-id"].clone();
    assert!(
        gem_sse_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/event-stream")
    );
    let gem_sse_txt = String::from_utf8(
        gem_sse_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(gem_sse_txt.contains("Gemini reply clean"));

    // Verify Gemini `:streamGenerateContent` WITHOUT `?alt=sse` returns valid JSON Array (`#22` Iron Law 5)!
    let gem_arr_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1beta/models/gemini-2.5-pro:streamGenerateContent?key={raw_key}"
                ))
                .header("x-request-id", "duplicate-caller-id")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(gem_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_arr_resp.status(), StatusCode::OK);
    assert_eq!(
        gem_arr_resp.headers()["x-request-id"],
        "duplicate-caller-id"
    );
    assert_ne!(gem_arr_resp.headers()["x-kin-ingress-id"], first_id);
    assert!(
        gem_arr_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json")
    );
    let gem_arr_bytes = gem_arr_resp.into_body().collect().await.unwrap().to_bytes();
    let parsed_arr: Value = serde_json::from_slice(&gem_arr_bytes)
        .expect("Gemini non-alt=sse stream must be valid JSON array");
    assert!(parsed_arr.is_array());
    // Verify Gemini WAF v2 scrubbed Claude Code identity to neutral `"You are a coding assistant."`!
    {
        let gcaps = gemini_captured.lock().unwrap();
        assert_eq!(gcaps.len(), 2);
        assert_ne!(gcaps[0]["request_id"], "duplicate-caller-id");
        assert_ne!(gcaps[0]["request_id"], gcaps[1]["request_id"]);
        let env_str = gcaps[0].to_string();
        assert!(
            !env_str.contains("Claude Code") && env_str.contains("You are a coding assistant."),
            "Gemini WAF v2 must scrub competitor identity: {env_str}"
        );
    }

    // D) All 3 token-counting endpoints return exact per-protocol schemas (`#22` Rule 6)!
    let ant_ct = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages/count_tokens")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"count my tokens please"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ant_ct.status(), StatusCode::OK);
    let ant_ct_json: Value =
        serde_json::from_slice(&ant_ct.into_body().collect().await.unwrap().to_bytes()).unwrap();
    // `"count my tokens please"` (22 ASCII chars): 4 (msg) + ceil(22/3.5)=7 + 3 (reply) = 14
    assert_eq!(
        ant_ct_json["input_tokens"].as_u64(),
        Some(14),
        "Anthropic /v1/messages/count_tokens must estimate locally even under legacy calibrated mode"
    );
    assert_eq!(
        ant_ct_hits.load(Ordering::SeqCst),
        0,
        "Anthropic /v1/messages/count_tokens must not hit mock upstream"
    );

    let ant_ct_alias = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/messages/count_tokens")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"count my tokens please"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ant_ct_alias.status(), StatusCode::OK);
    let ant_ct_alias_json: Value =
        serde_json::from_slice(&ant_ct_alias.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(ant_ct_alias_json["input_tokens"].as_u64(), Some(14));
    assert_eq!(ant_ct_hits.load(Ordering::SeqCst), 0);

    let resp_ct = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses/input_tokens")
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-5.4","input":"count responses tokens"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ct.status(), StatusCode::OK);
    let resp_ct_json: Value =
        serde_json::from_slice(&resp_ct.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(resp_ct_json["object"], "response.input_tokens");
    assert!(resp_ct_json["input_tokens"].as_u64().unwrap() > 0);

    let gem_ct = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1beta/models/gemini-2.5-pro:countTokens")
                .header("x-goog-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"contents":[{"role":"user","parts":[{"text":"count gemini tokens"}]}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_ct.status(), StatusCode::OK);
    let gem_ct_json: Value =
        serde_json::from_slice(&gem_ct.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(gem_ct_json["totalTokens"].as_u64().unwrap() > 0);

    // E) Regression (#41 P0-2 & P1-5): empty/missing `messages`/`input`/`contents` and empty `content: []`
    //    return 400 immediately WITHOUT cooling down healthy slots (`503 poolexhausted`)!
    for (bad_uri, bad_body) in [
        ("/v1/messages", r#"{"model":"claude-sonnet-4-6"}"#),
        (
            "/v1/messages",
            r#"{"model":"claude-sonnet-4-6","messages":[]}"#,
        ),
        (
            "/v1/messages",
            r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":[]}]}"#,
        ),
        (
            "/v1/chat/completions",
            r#"{"model":"claude-sonnet-4-6","messages":[]}"#,
        ),
        ("/v1/responses", r#"{"model":"gpt-5.4"}"#),
        (
            "/v1beta/models/gemini-2.5-pro:generateContent",
            r#"{"contents":[]}"#,
        ),
    ] {
        let bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(bad_uri)
                    .header("x-api-key", raw_key)
                    .header("x-goog-api-key", raw_key)
                    .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            bad_resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 on {bad_uri} body={bad_body}, got {}",
            bad_resp.status()
        );
    }

    // Under Wave 2 `#75` (`config/agy-acp-spec.json` parity), `prompt_overflow_policy` defaults
    // to `"truncate"`, so a 200KB prompt (>190KB `max_acp`, <4MiB `max_oom`) passes `PlatformBuilder`
    // (`200 OK`, delegated to CRAGGemini layered truncation), whereas >4MiB (`4_300_000` bytes)
    // triggers `PlatformBuilder` `InvalidDraft` post-acquire (`400 BAD_REQUEST`) WITHOUT cooling
    // down `gemini_env:genv1`!
    let truncatable_gem = json!({
        "contents": [{ "role": "user", "parts": [{ "text": "x".repeat(200_000) }] }]
    })
    .to_string();
    let truncatable_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1beta/models/gemini-2.5-pro:generateContent")
                .header("x-goog-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(truncatable_gem))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(truncatable_resp.status(), StatusCode::OK);

    let oom_gem = json!({
        "contents": [{ "role": "user", "parts": [{ "text": "x".repeat(4_300_000) }] }]
    })
    .to_string();
    let huge_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1beta/models/gemini-2.5-pro:generateContent")
                .header("x-goog-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(oom_gem))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(huge_resp.status(), StatusCode::BAD_REQUEST);

    // Subsequent healthy Gemini call MUST still succeed 200 OK (slot NOT poisoned into cooldown)!
    let follow_gem = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
                .header("x-goog-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(gem_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(follow_gem.status(), StatusCode::OK);
    let _ = follow_gem.into_body().collect().await.unwrap();
    let before = gemini_captured.lock().unwrap().len();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"gemini":{"waf_sanitizer":{"enabled":false}}}"#,
    )
    .unwrap();
    gateway_store::FleetSnapshotStore::reload_routing_now(wired.store.runtime_view.as_ref());
    let blocked = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
                .header("x-goog-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(gem_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(gemini_captured.lock().unwrap().len(), before);

    let _ = ModelFamily::Claude;
    wired.stop_background_jobs();
    wired
        .store
        .logs
        .drain(Duration::from_secs(5))
        .await
        .unwrap();
    let turns = codex_captured.lock().unwrap().clone();
    assert_eq!(turns.len(), 3);
    assert_ne!(turns[1]["request_id"], turns[2]["request_id"]);
    let client = pg.pool.get().await.unwrap();
    for (turn, device) in turns
        .iter()
        .zip([Some("device-u1"), Some(installation), None])
    {
        let turn_id = turn["request_id"].as_str().unwrap();
        let row = client
            .query_one(
                "SELECT u.id, u.inbound_device_id, a.hop_request_id, a.provider_request_id
                 FROM usage_logs u JOIN request_attempts a USING (request_id)
                 WHERE u.request_id = $1",
                &[&turn_id],
            )
            .await
            .unwrap();
        assert!(!row.get::<_, &str>(0).is_empty());
        assert_ne!(row.get::<_, &str>(0), turn_id);
        assert_eq!(row.get::<_, Option<&str>>(1), device);
        assert_eq!(row.get::<_, Option<&str>>(2), Some(turn_id));
        assert_eq!(row.get::<_, Option<&str>>(3), Some("provider-u1"));
    }
    drop(client);
    assert!(
        std::iter::from_fn(|| scheduler_events.try_recv().ok())
            .any(|event| event.request_id.as_deref() == Some(z_id.as_str()))
    );
    assert!(
        engine
            .query_sticky(&scheduler_proto::StickyQuery {
                machine_id: Some("machine-u1".into()),
                ..Default::default()
            })
            .total
            > 0
    );
    codex_uds_task.abort();
    gemini_uds_task.abort();
    ant_task.abort();
    drop(wired);
    pg.cleanup().await;
}
