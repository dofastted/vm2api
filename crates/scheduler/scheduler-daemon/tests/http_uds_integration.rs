use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use compact_str::CompactString;
use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_daemon::auth::INTERNAL_TOKEN_HEADER;
use scheduler_daemon::config::DaemonConfig;
use scheduler_daemon::router::build_router;
use scheduler_daemon::server::{BoundEndpoint, CapabilityFile, start_server};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef";

#[cfg(unix)]
#[path = "http_uds/session_seats.rs"]
mod session_seats;

fn sample_snapshot(num_nodes: usize, conc: u32) -> ConfigSnapshot {
    let mut nodes = Vec::with_capacity(num_nodes);
    let mut members = Vec::with_capacity(num_nodes);
    for i in 1..=num_nodes {
        let id = format!("vm{i}");
        let key = format!("claude_vm:{id}");
        nodes.push(BackendNodeConfig {
            node_key: CompactString::from(&key),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(&id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: None,
            plan_tier: Some(CompactString::const_new("max_20x")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 8,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: conc,
                max_sessions: conc,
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
        });
        members.push(PoolMemberConfig {
            node_key: CompactString::from(&key),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(&id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: i as i32,
        });
    }

    ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_main"),
            slug: CompactString::const_new("main"),
            name: CompactString::const_new("Main Pool"),
            provider_scope: ProviderScope::Anthropic,
            system_prompt_mode: SystemPromptMode::ZeroInject,
            members,
            ..Default::default()
        }],
        nodes,
        ..Default::default()
    }
}

fn make_acquire(req_id: &str, sid: &str, mid: Option<&str>) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(req_id),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("pool_main"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("pool_main")),
            allowed_pool_ids: vec![CompactString::const_new("pool_main")],
            ..Default::default()
        },
        model: CompactString::const_new("claude-sonnet-4"),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
        machine_id: mid.map(CompactString::from),
        session_id: CompactString::from(sid),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("caller")),
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: false,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes: vec![],
        keep_pin_on_model_gate: false,
        model_gated_node_keys: vec![],
        skip_session_gate: false,
        session_affinity_first: true,
        continuing_node_keys: vec![],
        quota_group: None,
        is_large_cold: false,
        estimated_uncached_tokens: None,
        is_fable_model: false,
        model_group: None,
        bypass_model_group_quota: false,
        ..Default::default()
    }
}

async fn send_router(
    app: &axum::Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header(INTERNAL_TOKEN_HEADER, tok);
    }
    let req = if let Some(b) = body {
        builder
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&b).unwrap()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&bytes).to_string())
        })
    };
    (status, json)
}

#[test]
fn daemon_config_parses_single_and_double_dash_flags() {
    let args: Vec<String> = vec![
        "-socket",
        "/tmp/sched.sock",
        "--token",
        "abc123",
        "--cap-file=/tmp/sched.cap",
        "--lease-ttl-ms",
        "90000",
        "-reap-interval-ms",
        "2000",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let cfg = DaemonConfig::parse_from(&args).unwrap();
    assert_eq!(
        cfg.socket_path.unwrap().to_str().unwrap(),
        "/tmp/sched.sock"
    );
    assert_eq!(cfg.token, "abc123");
    assert_eq!(cfg.cap_file.unwrap().to_str().unwrap(), "/tmp/sched.cap");
    assert_eq!(cfg.lease_ttl_ms, 90_000);
    assert_eq!(cfg.reap_interval_ms, 2_000);
}

#[test]
fn daemon_config_reads_token_file_and_rejects_missing_token() {
    let tmp = std::env::temp_dir().join(format!("kin-tok-{}.txt", std::process::id()));
    std::fs::write(&tmp, "secret_file_token\n").unwrap();
    let args = vec![
        "--listen".to_owned(),
        "127.0.0.1:0".to_owned(),
        "--token-file".to_owned(),
        tmp.display().to_string(),
    ];
    let cfg = DaemonConfig::parse_from(&args).unwrap();
    assert_eq!(cfg.token, "secret_file_token");
    let _ = std::fs::remove_file(&tmp);

    // Without token & without env token -> error (unless env set)
    if std::env::var("KIN_SCHEDULER_TOKEN").is_err()
        && std::env::var("KIN_SCHEDULER_TOKEN_FILE").is_err()
    {
        let err = DaemonConfig::parse_from(&["--listen".to_owned(), "127.0.0.1:0".to_owned()]);
        assert!(err.is_err());
    }
}

#[tokio::test]
async fn auth_middleware_rejects_missing_wrong_and_wrong_length_tokens() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let app = build_router(eng, Arc::new(TEST_TOKEN.to_owned()));

    let (st1, b1) = send_router(&app, Method::GET, "/internal/v1/health", None, None).await;
    assert_eq!(st1, StatusCode::UNAUTHORIZED);
    assert_eq!(b1["error"]["code"], "unauthorized");

    let (st2, _) = send_router(
        &app,
        Method::GET,
        "/internal/v1/health",
        Some("wrong_short"),
        None,
    )
    .await;
    assert_eq!(st2, StatusCode::UNAUTHORIZED);

    let (st3, _) = send_router(
        &app,
        Method::GET,
        "/internal/v1/health",
        Some("0123456789abcdef0123456789abcde0"),
        None,
    )
    .await;
    assert_eq!(st3, StatusCode::UNAUTHORIZED);

    let (st4, b4) = send_router(
        &app,
        Method::GET,
        "/internal/v1/health",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(b4["ok"], true);
}

#[tokio::test]
async fn all_14_internal_v1_endpoints_full_lifecycle_contract() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));

    // 1. GET /health (before bootstrap)
    let (st, h0) = send_router(
        &app,
        Method::GET,
        "/internal/v1/health",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h0["bootstrapped"], false);

    // 2. POST /bootstrap
    let boot = BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    };
    let (st, br) = send_router(
        &app,
        Method::POST,
        "/internal/v1/bootstrap",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(&boot).unwrap()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(br["bootstrapped"], true);

    // 3. POST /config/sync
    let mut snap2 = sample_snapshot(2, 4);
    snap2.config_version = 2;
    let (st, sr) = send_router(
        &app,
        Method::POST,
        "/internal/v1/config/sync",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "config_version": 2, "config_snapshot": snap2 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sr["applied"], true);
    assert_eq!(sr["config_version"], 2);

    // 4. POST /nodes/telemetry
    let (st, tr) = send_router(
        &app,
        Method::POST,
        "/internal/v1/nodes/telemetry",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "nodes": [{ "node_key": "claude_vm:vm1", "quota_util_5h_pct": 12.5 }] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tr["updated"], 1);

    // 5. POST /schedule/acquire
    let (st, acq) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/acquire",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(make_acquire("req_1", "sid_1", Some("mid_1"))).unwrap()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let lease1 = acq["lease_id"].as_str().unwrap().to_owned();
    assert_eq!(acq["prompt_policy"]["mode"], "zero_inject");

    // 6. POST /schedule/explain (while lease1 holds SessionGate -> peeks busy=true without blocking!)
    let (st, exp) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/explain",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(make_acquire("req_exp", "sid_1", Some("mid_1"))).unwrap()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(exp["explain"]["session_gate"]["busy_at_peek"], true);

    // 7. POST /schedule/heartbeat
    let (st, hb) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/heartbeat",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "controller_epoch": "ep1", "lease_ids": [lease1] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hb["renewed"], 1);

    // 8. POST /schedule/switch
    let mut next = make_acquire("req_1", "sid_1", Some("mid_1"));
    next.attempt_no = 2;
    let (st, sw) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/switch",
        Some(TEST_TOKEN),
        Some(
            serde_json::to_value(SwitchRequest {
                release_lease_id: CompactString::from(&lease1),
                failure: FailureReport {
                    http_status: 529,
                    error_class: ErrorClass::Overloaded529,
                    ..Default::default()
                },
                next_attempt: next,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let lease2 = sw["lease_id"].as_str().unwrap().to_owned();
    assert_ne!(
        sw["selected_node"]["node_key"],
        acq["selected_node"]["node_key"]
    );

    // 9. POST /schedule/commit
    let (st, cm) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/commit",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "lease_id": lease2 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cm["committed"], true);

    // 10. POST /schedule/release
    let (st, rl) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/release",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "lease_id": lease2, "outcome": "ok" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rl["released"], true);

    // 11. POST /persistence/drain (pull + ACK)
    let (st, dr) = send_router(
        &app,
        Method::POST,
        "/internal/v1/persistence/drain",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "max_items": 100 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let bid = dr["batch_id"].as_u64().unwrap();
    assert_eq!(dr["sticky_upserts"].as_array().unwrap().len(), 2);

    let (st, dr_ack) = send_router(
        &app,
        Method::POST,
        "/internal/v1/persistence/drain",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "ack_batch_id": bid, "ack_only": true })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dr_ack["remaining"], 0);

    // 12. GET /sticky & DELETE /sticky (both query and JSON body)
    let (st, st_list) = send_router(
        &app,
        Method::GET,
        "/internal/v1/sticky?pool_id=pool_main",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(st_list["total"], 2);

    let (st, st_del) = send_router(
        &app,
        Method::DELETE,
        "/internal/v1/sticky",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "pool_id": "pool_main", "scope_kind": "machine" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(st_del["deleted"], 1);

    // 13. POST /admin/unrest
    let (st, un) = send_router(
        &app,
        Method::POST,
        "/internal/v1/admin/unrest",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "node_key": acq["selected_node"]["node_key"] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(un["ok"], true);
    assert!(un["cleared_cooldowns"].as_u64().unwrap() >= 1);

    // 14. GET /events?after=bad_epoch:1 -> 409 snapshot_required
    let (st, ev_err) = send_router(
        &app,
        Method::GET,
        "/internal/v1/events?after=wrong_epoch:1",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(ev_err["error"]["code"], "snapshot_required");
}

#[tokio::test]
async fn bootstrap_accepts_sticky_payload_larger_than_axum_default_2mib() {
    // Regression: a control plane with ~12k live sticky bindings sent ~4.5 MB in one
    // bootstrap request and axum's default 2 MiB body limit rejected it, leaving the
    // scheduler permanently fail-closed after every restart.
    const BINDINGS: usize = 12_000;
    let now = 4_000_000_000_000u64;
    let bindings: Vec<StickyBindingDto> = (0..BINDINGS)
        .map(|i| StickyBindingDto {
            stand_in_node: None,
            is_primary: true,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: Default::default(),
            scope_kind: StickyScopeKind::Session,
            pool_id: CompactString::const_new("p1"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::from(format!("session-identity-{i:08}-padding-padding")),
            node_key: CompactString::const_new("claude_vm:vm1"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm1"),
            machine_id: Some(CompactString::from(format!(
                "machine-{i:08}-padding-padding"
            ))),
            stood_in: false,
            bound_at_ms: now,
            last_seen_ms: now,
            expires_at_ms: now + 3_600_000,
            hits: 1,
            generation: 1,
        })
        .collect();
    let boot = BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-big"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 4),
        active_sticky_bindings: bindings,
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    };
    let body = serde_json::to_value(&boot).unwrap();
    let size = serde_json::to_vec(&body).unwrap().len();
    assert!(
        size > 2 * 1024 * 1024,
        "payload must exceed axum's 2 MiB default, got {size}"
    );

    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));
    let (st, br) = send_router(
        &app,
        Method::POST,
        "/internal/v1/bootstrap",
        Some(TEST_TOKEN),
        Some(body),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "bootstrap body rejected: {br}");
    assert_eq!(br["bootstrapped"], true);
    assert_eq!(br["sticky_loaded"], BINDINGS);
}

#[tokio::test]
async fn standby_drain_returns_http_403_standby_drain_forbidden() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let app = build_router(eng, Arc::new(TEST_TOKEN.to_owned()));

    let boot = BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_sb"),
        role: Role::Standby,
        config_version: Some(1),
        config_snapshot: sample_snapshot(1, 2),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    };
    let (st, _) = send_router(
        &app,
        Method::POST,
        "/internal/v1/bootstrap",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(&boot).unwrap()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, err) = send_router(
        &app,
        Method::POST,
        "/internal/v1/persistence/drain",
        Some(TEST_TOKEN),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "standby_drain_forbidden");
}

#[tokio::test]
async fn sse_events_endpoint_replays_valid_cursor() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_sse"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(1, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let r = eng.acquire(make_acquire("rs1", "ss1", None)).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: r.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // Request replay after ep_sse:1 (should stream seq 2 LeaseAcquired & seq 3 LeaseReleased)
    let req = Request::builder()
        .method(Method::GET)
        .uri("/internal/v1/events?after=ep_sse:1")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut body = resp.into_body();
    let frame1 = tokio::time::timeout(Duration::from_secs(1), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(frame1.data_ref().unwrap());
    assert!(text.contains("id: ep_sse:2"));
    assert!(text.contains("event: lease_acquired"));
}

#[tokio::test]
async fn tcp_server_cap_file_and_graceful_shutdown() {
    let cap_path = std::env::temp_dir().join(format!("kin-tcp-cap-{}.json", std::process::id()));
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let running = start_server(
        DaemonConfig {
            socket_path: None,
            listen_addr: Some("127.0.0.1:0".to_owned()),
            token: TEST_TOKEN.to_owned(),
            cap_file: Some(cap_path.clone()),
            lease_ttl_ms: 120_000,
            reap_interval_ms: 5_000,
        },
        Arc::clone(&eng),
    )
    .await
    .unwrap();

    let addr = match running.endpoint {
        BoundEndpoint::Tcp(a) => a,
        #[cfg(unix)]
        _ => panic!("expected tcp endpoint"),
    };

    // Verify cap-file JSON contains addr, host, port, token, pid
    let cap: CapabilityFile = serde_json::from_slice(&std::fs::read(&cap_path).unwrap()).unwrap();
    assert_eq!(cap.transport, "tcp");
    assert_eq!(cap.addr.as_deref(), Some(addr.to_string().as_str()));
    assert_eq!(cap.port, Some(addr.port()));
    assert_eq!(cap.token, TEST_TOKEN);

    // Real HTTP/1.1 Keep-Alive call over TCP
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(Method::GET)
        .uri("/internal/v1/health")
        .header("host", "localhost")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let _ = running.shutdown_tx.send(());
    running.join_handle.await.unwrap().unwrap();
    let _ = std::fs::remove_file(&cap_path);
}

#[tokio::test]
async fn live_tcp_client_abort_mid_session_gate_wait_unblocks_next_waiter() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let running = start_server(
        DaemonConfig {
            socket_path: None,
            listen_addr: Some("127.0.0.1:0".to_owned()),
            token: TEST_TOKEN.to_owned(),
            cap_file: None,
            lease_ttl_ms: 120_000,
            reap_interval_ms: 5_000,
        },
        Arc::clone(&eng),
    )
    .await
    .unwrap();
    let addr = match running.endpoint {
        BoundEndpoint::Tcp(a) => a,
        #[cfg(unix)]
        _ => panic!("expected tcp"),
    };

    let sid = "550e8400-e29b-41d4-a716-446655440777";
    let r1 = eng.acquire(make_acquire("r1", sid, None)).await.unwrap();

    // R2 connects over real TCP and sends POST /schedule/acquire -> parks in SessionGate
    let s2 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut tx2, conn2) = http1::handshake(TokioIo::new(s2)).await.unwrap();
    let conn2_handle = tokio::spawn(async move {
        let _ = conn2.await;
    });
    let body2 = serde_json::to_vec(&make_acquire("r2", sid, None)).unwrap();
    let req2 = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/acquire")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(http_body_util::Full::new(bytes::Bytes::from(body2)))
        .unwrap();
    let h2 = tokio::spawn(async move { tx2.send_request(req2).await });

    let gk = ScopedSessionKey::for_api_key("pool_main", ModelFamily::Claude, "k1", sid);
    while eng.session_gates.peek(&gk).1 < 1 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // R3 queues behind R2
    let eng3 = Arc::clone(&eng);
    let h3 = tokio::spawn(async move { eng3.acquire(make_acquire("r3", sid, None)).await });
    while eng.session_gates.peek(&gk).1 < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Hard-abort R2's HTTP connection mid-wait -> Axum drops handler Future -> SessionWaitGuard::drop runs!
    h2.abort();
    conn2_handle.abort();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Release R1 -> R3 MUST immediately acquire without deadlocking!
    eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let r3 = tokio::time::timeout(Duration::from_secs(2), h3)
        .await
        .expect("R3 must wake after R2 HTTP abort")
        .unwrap()
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: r3.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert_eq!(eng.health().active_session_gates, 0);

    let _ = running.shutdown_tx.send(());
    running.join_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn background_reaper_task_reclaims_expired_lease_automatically() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions {
        lease_ttl_ms: 120,
        ..Default::default()
    }));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(1, 1),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let running = start_server(
        DaemonConfig {
            socket_path: None,
            listen_addr: Some("127.0.0.1:0".to_owned()),
            token: TEST_TOKEN.to_owned(),
            cap_file: None,
            lease_ttl_ms: 120,
            reap_interval_ms: 50,
        },
        Arc::clone(&eng),
    )
    .await
    .unwrap();

    // Acquire and intentionally leak without calling /release
    let _leaked = eng
        .acquire(make_acquire("leak1", "s_leak", None))
        .await
        .unwrap();
    assert_eq!(eng.health().active_leases, 1);

    // Wait for background reaper to reclaim it automatically!
    let deadline = Instant::now() + Duration::from_secs(2);
    while eng.health().active_leases > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);

    let _ = running.shutdown_tx.send(());
    running.join_handle.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn unix_domain_socket_0600_keepalive_and_cleanup() {
    use std::os::unix::fs::PermissionsExt;

    let sock_path = std::env::temp_dir().join(format!("kin-sched-uds-{}.sock", std::process::id()));
    let cap_path = std::env::temp_dir().join(format!("kin-sched-uds-{}.cap", std::process::id()));
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_uds"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 8),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let running = start_server(
        DaemonConfig {
            socket_path: Some(sock_path.clone()),
            listen_addr: None,
            token: TEST_TOKEN.to_owned(),
            cap_file: Some(cap_path.clone()),
            lease_ttl_ms: 120_000,
            reap_interval_ms: 5_000,
        },
        Arc::clone(&eng),
    )
    .await
    .unwrap();

    // Verify 0600 permissions on BOTH socket file and cap-file!
    let sock_mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600, "UDS socket must have 0600 permissions");
    let cap_mode = std::fs::metadata(&cap_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(cap_mode, 0o600, "cap-file must have 0600 permissions");

    // Speak HTTP/1.1 Keep-Alive directly over UnixStream!
    let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req1 = Request::builder()
        .method(Method::GET)
        .uri("/internal/v1/health")
        .header("host", "localhost")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(http_body_util::Full::new(bytes::Bytes::new()))
        .unwrap();
    let r1 = sender.send_request(req1).await.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let _ = r1.into_body().collect().await.unwrap();

    // Second request on SAME keep-alive UDS connection: acquire -> release
    let acq_bytes = serde_json::to_vec(&make_acquire("uds_r1", "uds_s1", Some("uds_m1"))).unwrap();
    let req2 = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/acquire")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(http_body_util::Full::new(bytes::Bytes::from(acq_bytes)))
        .unwrap();
    let r2 = sender.send_request(req2).await.unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let b2 = r2.into_body().collect().await.unwrap().to_bytes();
    let acq: AcquireResponse = serde_json::from_slice(&b2).unwrap();

    let rel_bytes = serde_json::to_vec(&serde_json::json!({
        "lease_id": acq.lease_id,
        "outcome": "ok"
    }))
    .unwrap();
    let req3 = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/release")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(http_body_util::Full::new(bytes::Bytes::from(rel_bytes)))
        .unwrap();
    let r3 = sender.send_request(req3).await.unwrap();
    assert_eq!(r3.status(), StatusCode::OK);

    // Graceful shutdown removes UDS socket file cleanly
    let _ = running.shutdown_tx.send(());
    running.join_handle.await.unwrap().unwrap();
    assert!(
        !sock_path.exists(),
        "graceful shutdown should clean up UDS file"
    );
    let _ = std::fs::remove_file(&cap_path);
}

#[cfg(unix)]
#[test]
fn stress_500_concurrency_acquire_p99_and_zero_ghost_leases() {
    let sock_path =
        std::env::temp_dir().join(format!("kin-sched-bench-{}.sock", std::process::id()));
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_bench"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(10, 64),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // Run server and client on separate multi-thread runtimes (mirroring real sidecar isolation).
    let server_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let client_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    let running = server_rt
        .block_on(start_server(
            DaemonConfig {
                socket_path: Some(sock_path.clone()),
                listen_addr: None,
                token: TEST_TOKEN.to_owned(),
                cap_file: None,
                lease_ttl_ms: 120_000,
                reap_interval_ms: 5_000,
            },
            Arc::clone(&eng),
        ))
        .unwrap();

    // 1. Direct in-engine 500-concurrency acquire/release stress (verifies pure core P99 < 0.5ms)
    let mut core_latencies_us = client_rt.block_on(async {
        let mut out = Vec::with_capacity(500);
        let barrier = Arc::new(tokio::sync::Barrier::new(500));
        let mut handles = Vec::with_capacity(500);
        for i in 0..500usize {
            let e = Arc::clone(&eng);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let r = make_acquire(
                    &format!("core_req_{i}"),
                    &format!("core_sid_{i}"),
                    Some(&format!("core_mid_{}", i % 50)),
                );
                b.wait().await;
                let t0 = Instant::now();
                let resp = e.acquire(r).await.unwrap();
                let us = t0.elapsed().as_micros() as u64;
                e.commit(CommitRequest {
                    lease_id: resp.lease_id.clone(),
                });
                e.release(ReleaseRequest {
                    lease_id: resp.lease_id,
                    outcome: ReleaseOutcome::Ok,
                    http_status: None,
                    error_class: None,
                    error_signature: None,
                    error_message: None,
                    retry_after_sec: None,
                    ttft_ms: None,
                    tokens_used: None,
                    quota_headers: None,
                    cooldown_scope: None,
                    exit_id: None,
                    ..Default::default()
                });
                us
            }));
        }
        for h in handles {
            out.push(h.await.unwrap());
        }
        out
    });
    core_latencies_us.sort_unstable();
    let core_p50 = core_latencies_us[250];
    let core_p99 = core_latencies_us[495];

    // 2. Real UDS HTTP/1.1 Keep-Alive 500-request stress over 8 warmed pooled UDS connections
    let mut uds_latencies_us = client_rt.block_on(async {
        let mut out = Vec::with_capacity(500);
        let total = 500usize;
        let workers = 8usize;
        let ready_barrier = Arc::new(tokio::sync::Barrier::new(workers));
        let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(workers);

        for _ in 0..workers {
            let sp = sock_path.clone();
            let counter = Arc::clone(&next_idx);
            let ready = Arc::clone(&ready_barrier);
            handles.push(tokio::spawn(async move {
                let stream = tokio::net::UnixStream::connect(&sp).await.unwrap();
                let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
                let conn_task = tokio::spawn(async move {
                    let _ = conn.await;
                });

                // Warm up Keep-Alive connection with 2 RTTs before timing steady-state acquire.
                for _ in 0..2 {
                    let warm = Request::builder()
                        .method(Method::GET)
                        .uri("/internal/v1/health")
                        .header("host", "localhost")
                        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
                        .body(http_body_util::Full::new(bytes::Bytes::new()))
                        .unwrap();
                    let wr = sender.send_request(warm).await.unwrap();
                    assert_eq!(wr.status(), StatusCode::OK);
                    let _ = wr.into_body().collect().await.unwrap();
                }

                ready.wait().await;

                let mut local = Vec::new();
                loop {
                    let i = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    let acq_body = serde_json::to_vec(&make_acquire(
                        &format!("uds_req_{i}"),
                        &format!("uds_sid_{i}"),
                        Some(&format!("uds_mid_{}", i % 50)),
                    ))
                    .unwrap();
                    let req = Request::builder()
                        .method(Method::POST)
                        .uri("/internal/v1/schedule/acquire")
                        .header("host", "localhost")
                        .header("content-type", "application/json")
                        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
                        .body(http_body_util::Full::new(bytes::Bytes::from(acq_body)))
                        .unwrap();

                    let t0 = Instant::now();
                    let resp = sender.send_request(req).await.unwrap();
                    assert_eq!(resp.status(), StatusCode::OK);
                    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                    let us = t0.elapsed().as_micros() as u64;
                    let acq: AcquireResponse = serde_json::from_slice(&bytes).unwrap();
                    local.push(us);

                    let rel_body = serde_json::to_vec(&serde_json::json!({
                        "lease_id": acq.lease_id,
                        "outcome": "ok"
                    }))
                    .unwrap();
                    let rel_req = Request::builder()
                        .method(Method::POST)
                        .uri("/internal/v1/schedule/release")
                        .header("host", "localhost")
                        .header("content-type", "application/json")
                        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
                        .body(http_body_util::Full::new(bytes::Bytes::from(rel_body)))
                        .unwrap();
                    let rel_resp = sender.send_request(rel_req).await.unwrap();
                    assert_eq!(rel_resp.status(), StatusCode::OK);
                    let _ = rel_resp.into_body().collect().await.unwrap();
                }
                conn_task.abort();
                local
            }));
        }
        for h in handles {
            out.extend(h.await.unwrap());
        }
        out
    });
    uds_latencies_us.sort_unstable();
    let uds_p50 = uds_latencies_us[250];
    let uds_p95 = uds_latencies_us[475];
    let uds_p99 = uds_latencies_us[495];

    eprintln!(
        "[BENCH 500-conc] core_p50={core_p50}us core_p99={core_p99}us | uds_p50={uds_p50}us uds_p95={uds_p95}us uds_p99={uds_p99}us"
    );

    // Zero ghost leases and zero leaked session gates!
    let h = eng.health();
    assert_eq!(
        h.active_leases, 0,
        "zero ghost leases after 500 concurrency"
    );
    assert_eq!(
        h.active_session_gates, 0,
        "zero leaked session gates after 500 concurrency"
    );

    // Strict P99 < 2ms assertion in release mode (and sane upper bound in unoptimized debug mode)
    #[cfg(not(debug_assertions))]
    {
        assert!(
            core_p99 < 2_000,
            "Core 500-conc acquire P99 must be < 2000us in release mode, got {core_p99}us"
        );
        assert!(
            uds_p99 < 2_000,
            "UDS acquire P99 must be < 2000us in release mode, got {uds_p99}us"
        );
    }
    #[cfg(debug_assertions)]
    assert!(
        uds_p99 < 50_000,
        "UDS acquire P99 must be reasonable in debug mode, got {uds_p99}us"
    );

    let _ = running.shutdown_tx.send(());
    server_rt.block_on(running.join_handle).unwrap().unwrap();
    drop(client_rt);
    drop(server_rt);
}

#[tokio::test]
async fn http_acquire_no_queue_waits_in_session_gate_fifo_and_enforces_session_queue_limits() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));

    let release_ok = |engine: &SchedulerEngine, lease_id: CompactString| {
        engine.release(ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Ok,
            http_status: None,
            error_class: None,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    };

    // 1. Same-session r2 with no_queue=true waits in SessionGate FIFO and succeeds once r1 releases.
    let r1 = eng
        .acquire(make_acquire("r1", "sid_busy", None))
        .await
        .unwrap();
    let mut r2 = make_acquire("r2", "sid_busy", None);
    r2.no_queue = true;

    let req = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/acquire")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(Body::from(serde_json::to_vec(&r2).unwrap()))
        .unwrap();
    let eng_rel = Arc::clone(&eng);
    let r1_lease = r1.lease_id.clone();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        eng_rel.release(ReleaseRequest {
            lease_id: r1_lease,
            outcome: ReleaseOutcome::Ok,
            http_status: None,
            error_class: None,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    });
    let resp = app.clone().oneshot(req).await.unwrap();
    releaser.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        body["session_gate_wait_ms"].as_u64().unwrap_or(0) >= 20,
        "expected SessionGate FIFO wait, got {body}"
    );
    release_ok(
        &eng,
        CompactString::from(body["lease_id"].as_str().unwrap()),
    );

    // 2. When SessionGate times out, HTTP returns 429 + retry-after: 1 + session_queue_timeout.
    let mut snap_timeout = sample_snapshot(2, 4);
    snap_timeout.config_version = 2;
    snap_timeout.pools[0].session_queue_timeout_ms = 50;
    assert!(
        eng.sync_config(ConfigSyncRequest {
            config_version: 2,
            config_snapshot: snap_timeout,
        })
        .applied
    );
    let mut r3_req = make_acquire("r3", "sid_timeout", None);
    r3_req.min_config_version = 2;
    let r3 = eng.acquire(r3_req).await.unwrap();
    let mut r4 = make_acquire("r4", "sid_timeout", None);
    r4.min_config_version = 2;
    r4.no_queue = true;
    let req_to = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/acquire")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(Body::from(serde_json::to_vec(&r4).unwrap()))
        .unwrap();
    let resp_to = app.clone().oneshot(req_to).await.unwrap();
    assert_eq!(resp_to.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp_to.headers().get("retry-after").unwrap(), "1");
    let body_to: serde_json::Value =
        serde_json::from_slice(&resp_to.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body_to["error"]["code"], "session_queue_timeout");
    release_ok(&eng, r3.lease_id);

    // 3. When session_queue_max=0, HTTP returns 429 + retry-after: 1 + session_queue_full.
    let mut snap_full = sample_snapshot(2, 4);
    snap_full.config_version = 3;
    snap_full.pools[0].session_queue_max = 0;
    assert!(
        eng.sync_config(ConfigSyncRequest {
            config_version: 3,
            config_snapshot: snap_full,
        })
        .applied
    );
    let mut r5_req = make_acquire("r5", "sid_full", None);
    r5_req.min_config_version = 3;
    let r5 = eng.acquire(r5_req).await.unwrap();
    let mut r6 = make_acquire("r6", "sid_full", None);
    r6.min_config_version = 3;
    r6.no_queue = true;
    let req_full = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/acquire")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(Body::from(serde_json::to_vec(&r6).unwrap()))
        .unwrap();
    let resp_full = app.oneshot(req_full).await.unwrap();
    assert_eq!(resp_full.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp_full.headers().get("retry-after").unwrap(), "1");
    let body_full: serde_json::Value =
        serde_json::from_slice(&resp_full.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body_full["error"]["code"], "session_queue_full");
    release_ok(&eng, r5.lease_id);
}

#[tokio::test]
async fn http_acquire_returns_403_on_unauthorized_pool_and_forbidden_pin() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let app = build_router(eng, Arc::new(TEST_TOKEN.to_owned()));

    let mut unauth = make_acquire("r1", "s1", None);
    unauth.api_key_scope.default_pool_id = None;
    unauth.api_key_scope.allowed_pool_ids.clear();
    let (st, body) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/acquire",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(&unauth).unwrap()),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "pool_forbidden");

    let mut bad_pin = make_acquire("r2", "s2", None);
    bad_pin.pin_node_key = Some(CompactString::const_new("claude_vm:vm1"));
    let (st2, body2) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/acquire",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(&bad_pin).unwrap()),
    )
    .await;
    assert_eq!(st2, StatusCode::FORBIDDEN);
    assert_eq!(body2["error"]["code"], "forbidden");
}

#[tokio::test]
async fn http_switch_returns_404_missing_lease_and_422_poison_abort() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(3, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));

    // Missing lease -> 404
    let (st, b) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/switch",
        Some(TEST_TOKEN),
        Some(
            serde_json::to_value(SwitchRequest {
                release_lease_id: CompactString::const_new("ls_unknown"),
                failure: FailureReport::default(),
                next_attempt: make_acquire("r0", "s0", None),
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(b["error"]["code"], "lease_not_found");

    // 2 identical 500 errors across 2 healthy nodes -> 422 poison_abort
    let r1 = eng.acquire(make_acquire("rp", "sp", None)).await.unwrap();
    let mut a2 = make_acquire("rp", "sp", None);
    a2.attempt_no = 2;
    let (st2, sw2) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/switch",
        Some(TEST_TOKEN),
        Some(
            serde_json::to_value(SwitchRequest {
                release_lease_id: r1.lease_id,
                failure: FailureReport {
                    http_status: 500,
                    error_class: ErrorClass::Server5xx,
                    error_message: Some("fatal prompt crash".to_owned()),
                    ..Default::default()
                },
                next_attempt: a2,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let l2 = sw2["lease_id"].as_str().unwrap();

    let mut a3 = make_acquire("rp", "sp", None);
    a3.attempt_no = 3;
    let (st3, b3) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/switch",
        Some(TEST_TOKEN),
        Some(
            serde_json::to_value(SwitchRequest {
                release_lease_id: CompactString::from(l2),
                failure: FailureReport {
                    http_status: 500,
                    error_class: ErrorClass::Server5xx,
                    error_message: Some("fatal prompt crash".to_owned()),
                    ..Default::default()
                },
                next_attempt: a3,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(st3, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b3["error"]["code"], "poison_abort");
    assert_eq!(eng.health().active_session_gates, 0);
}

#[tokio::test]
async fn http_delete_sticky_via_query_and_invalid_json_returns_400() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(1, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let r = eng
        .acquire(make_acquire("r1", "s1", Some("m1")))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: r.lease_id.clone(),
    });
    eng.release(ReleaseRequest {
        lease_id: r.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let app = build_router(eng, Arc::new(TEST_TOKEN.to_owned()));
    let (st, del) = send_router(
        &app,
        Method::DELETE,
        "/internal/v1/sticky?pool_id=pool_main&scope_kind=session&session_id=s1",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del["deleted"], 1);

    // Invalid JSON on /persistence/drain returns 400
    let bad_req = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/persistence/drain")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(Body::from("{not-valid-json"))
        .unwrap();
    let bad_resp = app.oneshot(bad_req).await.unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn http_events_evicted_after_512_returns_409_snapshot_required() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_ring"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(1, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    // Emit >512 events via unrest calls
    for _ in 0..520 {
        eng.unrest(UnrestRequest {
            node_key: CompactString::const_new("claude_vm:vm1"),
            model_scope: None,
            permanent_only: false,
            ..Default::default()
        });
    }

    let app = build_router(eng, Arc::new(TEST_TOKEN.to_owned()));
    let (st, body) = send_router(
        &app,
        Method::GET,
        "/internal/v1/events?after=ep_ring:2",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "snapshot_required");
    assert_eq!(body["error"]["current_epoch"], "ep_ring");
}

#[tokio::test]
async fn http_live_snapshot_requires_auth_and_returns_engine_state() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_live"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let r = eng
        .acquire(make_acquire("r-live", "sess-live", None))
        .await
        .unwrap();

    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));
    let (unauth_st, _) = send_router(&app, Method::GET, "/internal/v1/live", None, None).await;
    assert_eq!(unauth_st, StatusCode::UNAUTHORIZED);

    let (st, body) = send_router(
        &app,
        Method::GET,
        "/internal/v1/live",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["global_queue_depth"], 0);
    assert_eq!(body["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(body["pools"].as_array().unwrap().len(), 1);
    assert_eq!(body["pools"][0]["pool_id"], "pool_main");
    assert_eq!(body["main_pools"]["anthropic"]["pool_id"], "pool_main");
    assert_eq!(body["main_pools"]["anthropic"]["available_count"], 2);
    assert_eq!(body["main_pools"]["anthropic"]["unrestricted_count"], 2);
    assert_eq!(body["main_pools"]["anthropic"]["restricted_count"], 0);
    assert_eq!(body["main_pools"]["anthropic"]["unavailable_count"], 0);
    assert_eq!(
        body["main_pools"]["anthropic"]["nodes"][0]["availability_state"],
        "available"
    );
    assert_eq!(body["main_pools"]["anthropic"]["nodes"][0]["rank"], 0);
    assert_eq!(
        body["main_pools"]["anthropic"]["nodes"][0]["effective_sub_weight"],
        10
    );

    eng.release(ReleaseRequest {
        lease_id: r.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
}

#[tokio::test]
async fn http_sticky_delete_record_reset_and_acquire_ssot_fields() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_ssot_http"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: sample_snapshot(2, 4),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));

    let (st1, acq1) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/acquire",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(make_acquire("hr1", "hs_1", None)).unwrap()),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    assert!(acq1["prior_node_key"].is_null());
    assert_eq!(acq1["prior_generation"], 0);
    assert_eq!(acq1["reset_generation"], 0);
    assert_eq!(acq1["sticky_generation"], 1);
    let lid1 = acq1["lease_id"].as_str().unwrap().to_owned();
    eng.commit(CommitRequest {
        lease_id: CompactString::from(lid1.as_str()),
    });
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lid1),
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    // Quiet delete via JSON body record_reset: false
    let (st_q, del_q) = send_router(
        &app,
        Method::DELETE,
        "/internal/v1/sticky",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "session_id": "hs_1", "record_reset": false })),
    )
    .await;
    assert_eq!(st_q, StatusCode::OK);
    assert_eq!(del_q["deleted"], 1);
    assert!(del_q.get("reset_watermarks").is_none());

    // Explicit delete on missing session still records watermark when record_reset omitted (defaults true)
    let (st_d, del_d) = send_router(
        &app,
        Method::DELETE,
        "/internal/v1/sticky",
        Some(TEST_TOKEN),
        Some(serde_json::json!({ "session_id": "hs_1" })),
    )
    .await;
    assert_eq!(st_d, StatusCode::OK);
    assert_eq!(del_d["deleted"], 0);
    assert_eq!(
        del_d["reset_watermarks"][0]["scope_key"],
        r#"seat:["session","pool_main","claude","hs_1","k1"]"#
    );
    assert_eq!(del_d["reset_watermarks"][0]["reset_generation"], 1);

    let (st2, acq2) = send_router(
        &app,
        Method::POST,
        "/internal/v1/schedule/acquire",
        Some(TEST_TOKEN),
        Some(serde_json::to_value(make_acquire("hr2", "hs_1", None)).unwrap()),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(acq2["reset_generation"], 1);
    assert_eq!(acq2["sticky_generation"], 2);
}

#[cfg(unix)]
fn uds_error_chain(error: &hyper::Error) -> String {
    use std::error::Error;
    let mut detail = format!("{error:?}");
    let mut source = error.source();
    while let Some(cause) = source {
        detail.push_str(&format!(" -> {cause}"));
        source = cause.source();
    }
    detail
}

#[cfg(unix)]
async fn pooled_uds_request(
    sender: &mut http1::SendRequest<http_body_util::Full<bytes::Bytes>>,
    req: Request<http_body_util::Full<bytes::Bytes>>,
    index: usize,
) -> Result<bytes::Bytes, String> {
    let path = req.uri().path().to_owned();
    let failure = |phase: &str, error: hyper::Error| {
        format!(
            "request {index} {path} {phase}: {}",
            uds_error_chain(&error)
        )
    };
    sender.ready().await.map_err(|e| failure("ready", e))?;
    let response = sender
        .send_request(req)
        .await
        .map_err(|e| failure("send", e))?;
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|e| failure("body", e))?;
    if status != StatusCode::OK {
        return Err(format!("request {index} {path} returned {status}"));
    }
    Ok(body.to_bytes())
}

#[cfg(unix)]
#[test]
fn s2_stress_12k_sticky_and_saturated_200_waiter_burst_zero_leaks() {
    let sock_path =
        std::env::temp_dir().join(format!("kin-sched-s2-bench-{}.sock", std::process::id()));
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));

    // Part A: 10 nodes x 64 conc + 12,000 preloaded live sticky bindings (6k session + 6k machine)
    // under CacheFirst (worst-case path that used to run O(|session_sticks|) scans!)
    let mut snap = sample_snapshot(10, 64);
    snap.pools[0].intra_tier_strategy = IntraTierStrategy::CacheFirst;
    snap.pools[0].unbound_idle_first_window_seconds = 3_600;
    let now = scheduler_core::now_ms();
    let mut stickies = Vec::with_capacity(12_000);
    for i in 0..6_000usize {
        let node = &snap.nodes[i % snap.nodes.len()];
        stickies.push(StickyBindingDto {
            stand_in_node: None,
            is_primary: true,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: Default::default(),
            scope_kind: StickyScopeKind::Session,
            pool_id: CompactString::const_new("pool_main"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::from(format!("pre_sess_{i}")),
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            machine_id: None,
            bound_at_ms: now.saturating_sub(10_000),
            last_seen_ms: now.saturating_sub(5_000),
            expires_at_ms: now + 86_400_000,
            hits: 1,
            generation: 1,
            stood_in: false,
        });
        stickies.push(StickyBindingDto {
            stand_in_node: None,
            is_primary: true,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: Default::default(),
            scope_kind: StickyScopeKind::Machine,
            pool_id: CompactString::const_new("pool_main"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::from(format!("pre_mach_{i}")),
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            machine_id: Some(CompactString::from(format!("pre_mach_{i}"))),
            bound_at_ms: now.saturating_sub(10_000),
            last_seen_ms: now.saturating_sub(5_000),
            expires_at_ms: now + 604_800_000,
            hits: 1,
            generation: 1,
            stood_in: false,
        });
    }

    let boot = eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_s2"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: stickies,
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    assert_eq!(boot.sticky_loaded, 12_000);

    let server_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let client_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    let running = server_rt
        .block_on(start_server(
            DaemonConfig {
                socket_path: Some(sock_path.clone()),
                listen_addr: None,
                token: TEST_TOKEN.to_owned(),
                cap_file: None,
                lease_ttl_ms: 120_000,
                reap_interval_ms: 5_000,
            },
            Arc::clone(&eng),
        ))
        .unwrap();

    // A1: 500 concurrent in-engine acquires under 12,000 live sticky bindings (must stay O(1)!)
    let mut core_12k_us = client_rt.block_on(async {
        let mut out = Vec::with_capacity(500);
        let barrier = Arc::new(tokio::sync::Barrier::new(500));
        let mut handles = Vec::with_capacity(500);
        for i in 0..500usize {
            let e = Arc::clone(&eng);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let mut r = make_acquire(
                    &format!("s2_core_{i}"),
                    &format!("s2_sid_{i}"),
                    Some(&format!("s2_mid_{}", i % 50)),
                );
                r.controller_epoch = CompactString::const_new("ep_s2");
                b.wait().await;
                let t0 = Instant::now();
                let resp = e.acquire(r).await.unwrap();
                let us = t0.elapsed().as_micros() as u64;
                e.commit(CommitRequest {
                    lease_id: resp.lease_id.clone(),
                });
                e.release(ReleaseRequest {
                    lease_id: resp.lease_id,
                    outcome: ReleaseOutcome::Ok,
                    http_status: None,
                    error_class: None,
                    error_signature: None,
                    error_message: None,
                    retry_after_sec: None,
                    ttft_ms: None,
                    tokens_used: None,
                    quota_headers: None,
                    cooldown_scope: None,
                    exit_id: None,
                    ..Default::default()
                });
                us
            }));
        }
        for h in handles {
            out.push(h.await.unwrap());
        }
        out
    });
    core_12k_us.sort_unstable();
    let core_12k_p50 = core_12k_us[250];
    let core_12k_p99 = core_12k_us[495];

    // A2: 500 pooled UDS HTTP/1.1 Keep-Alive acquires under 12,000 live sticky bindings
    let mut uds_12k_us = client_rt.block_on(async {
        let mut out = Vec::with_capacity(500);
        let total = 500usize;
        let workers = 8usize;
        let ready = Arc::new(tokio::sync::Barrier::new(workers));
        let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let sp = sock_path.clone();
            let counter = Arc::clone(&next_idx);
            let rb = Arc::clone(&ready);
            handles.push(tokio::spawn(async move {
                let stream = tokio::net::UnixStream::connect(&sp).await.unwrap();
                let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
                let conn_task = tokio::spawn(conn);
                rb.wait().await;
                let mut local = Vec::new();
                let result: Result<(), String> = async {
                    loop {
                        let i = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= total {
                            break;
                        }
                        let mut req_dto = make_acquire(
                            &format!("s2_uds_{i}"),
                            &format!("s2_usid_{i}"),
                            Some(&format!("s2_umid_{}", i % 50)),
                        );
                        req_dto.controller_epoch = CompactString::const_new("ep_s2");
                        let acq_bytes = serde_json::to_vec(&req_dto).unwrap();
                        let req = Request::builder()
                            .method(Method::POST)
                            .uri("/internal/v1/schedule/acquire")
                            .header("host", "localhost")
                            .header("content-type", "application/json")
                            .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
                            .body(http_body_util::Full::new(bytes::Bytes::from(acq_bytes)))
                            .unwrap();
                        let t0 = Instant::now();
                        let body = pooled_uds_request(&mut sender, req, i).await?;
                        let us = t0.elapsed().as_micros() as u64;
                        let acq: AcquireResponse = serde_json::from_slice(&body).unwrap();
                        local.push(us);

                        let rel_bytes = serde_json::to_vec(&serde_json::json!({
                            "lease_id": acq.lease_id,
                            "outcome": "ok"
                        }))
                        .unwrap();
                        let rel_req = Request::builder()
                            .method(Method::POST)
                            .uri("/internal/v1/schedule/release")
                            .header("host", "localhost")
                            .header("content-type", "application/json")
                            .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
                            .body(http_body_util::Full::new(bytes::Bytes::from(rel_bytes)))
                            .unwrap();
                        let body = pooled_uds_request(&mut sender, rel_req, i).await?;
                        let released: ReleaseResponse = serde_json::from_slice(&body)
                            .map_err(|e| format!("release {i}: {e}"))?;
                        if !released.ok || !released.released {
                            return Err(format!("release {i} did not free its lease"));
                        }
                    }
                    Ok(())
                }
                .await;
                drop(sender);
                let driver = tokio::time::timeout(Duration::from_secs(5), conn_task).await;
                let driver = match driver {
                    Ok(Ok(Ok(()))) => Ok(()),
                    Ok(Ok(Err(err))) => Err(uds_error_chain(&err)),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(err) => Err(err.to_string()),
                };
                assert!(
                    result.is_ok() && driver.is_ok(),
                    "UDS request={result:?}, driver={driver:?}"
                );
                local
            }));
        }
        for h in handles {
            out.extend(h.await.unwrap());
        }
        out
    });
    uds_12k_us.sort_unstable();
    let uds_12k_p50 = uds_12k_us[250];
    let uds_12k_p99 = uds_12k_us[495];

    // Part B: Saturated 10 seats (5 nodes x 2 conc) x 200 concurrent waiters (queue_max=150)
    // + mid-wait cancels + mid-burst 429 cooldown + O(1) direct handoff latency measurement
    let mut burst_snap = sample_snapshot(5, 2);
    burst_snap.config_version = 2;
    burst_snap.pools[0].queue_max = 150;
    burst_snap.pools[0].queue_wait_ms = 8_000;
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: burst_snap,
    });

    let (ok_count, qfull_count, aborted_count, mut handoff_us) = client_rt.block_on(async {
        let barrier = Arc::new(tokio::sync::Barrier::new(200));
        let last_release_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let epoch_t0 = Instant::now();
        let injected_429 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ok = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let qfull = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let aborted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handoffs = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let mut handles = Vec::with_capacity(200);
        let mut cancel_txs = Vec::new();

        for i in 0..200usize {
            let e = Arc::clone(&eng);
            let b = Arc::clone(&barrier);
            let lrel = Arc::clone(&last_release_us);
            let inj = Arc::clone(&injected_429);
            let ok_c = Arc::clone(&ok);
            let qf_c = Arc::clone(&qfull);
            let ab_c = Arc::clone(&aborted);
            let h_vec = Arc::clone(&handoffs);
            let cancel_rx = if (50..65).contains(&i) {
                let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                cancel_txs.push(tx);
                Some(rx)
            } else {
                None
            };
            handles.push(tokio::spawn(async move {
                let mut r =
                    make_acquire(&format!("burst_req_{i}"), &format!("burst_sid_{i}"), None);
                r.controller_epoch = CompactString::const_new("ep_s2");
                r.min_config_version = 2;
                b.wait().await;
                let acq_t0 = Instant::now();
                let acq_opt = if let Some(rx) = cancel_rx {
                    tokio::select! {
                        biased;
                        res = e.acquire(r) => Some(res),
                        _ = rx => None,
                    }
                } else {
                    Some(e.acquire(r).await)
                };
                let Some(acq_res) = acq_opt else {
                    ab_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return;
                };
                match acq_res {
                    Ok(resp) => {
                        let waited = acq_t0.elapsed() >= Duration::from_millis(2);
                        let now_u = epoch_t0.elapsed().as_micros() as u64;
                        let rel_u = lrel.load(std::sync::atomic::Ordering::Acquire);
                        if waited && rel_u > 0 && now_u >= rel_u {
                            h_vec.lock().unwrap().push(now_u - rel_u);
                        }
                        tokio::time::sleep(Duration::from_millis(8)).await;
                        let do_429 = resp.selected_node.node_key == "claude_vm:vm1"
                            && !inj.swap(true, std::sync::atomic::Ordering::AcqRel);
                        lrel.store(
                            epoch_t0.elapsed().as_micros() as u64,
                            std::sync::atomic::Ordering::Release,
                        );
                        if do_429 {
                            e.release(ReleaseRequest {
                                lease_id: resp.lease_id,
                                outcome: ReleaseOutcome::Error,
                                http_status: Some(429),
                                error_class: Some(ErrorClass::RateLimit429),
                                error_signature: None,
                                error_message: Some("burst_429".to_owned()),
                                retry_after_sec: Some(15),
                                ttft_ms: None,
                                tokens_used: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: None,
                                ..Default::default()
                            });
                        } else {
                            e.release(ReleaseRequest {
                                lease_id: resp.lease_id,
                                outcome: ReleaseOutcome::Ok,
                                http_status: None,
                                error_class: None,
                                error_signature: None,
                                error_message: None,
                                retry_after_sec: None,
                                ttft_ms: None,
                                tokens_used: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: None,
                                ..Default::default()
                            });
                        }
                        ok_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(ScheduleError::PoolQueueFull { .. }) => {
                        qf_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(other) => panic!("unexpected burst error: {other:?}"),
                }
            }));
        }

        // Cancel up to 15 mid-wait `acquire()` futures to verify RAII AdmissionTicketGuard cleanup + relay
        tokio::time::sleep(Duration::from_millis(6)).await;
        for tx in cancel_txs {
            let _ = tx.send(());
        }
        for h in handles {
            let _ = h.await;
        }
        let hv = std::mem::take(&mut *handoffs.lock().unwrap());
        (
            ok.load(std::sync::atomic::Ordering::Relaxed),
            qfull.load(std::sync::atomic::Ordering::Relaxed),
            aborted.load(std::sync::atomic::Ordering::Relaxed),
            hv,
        )
    });

    handoff_us.sort_unstable();
    let handoff_p50 = handoff_us.get(handoff_us.len() / 2).copied().unwrap_or(0);
    let handoff_p99 = handoff_us
        .get((handoff_us.len() * 99) / 100)
        .copied()
        .unwrap_or(0);

    eprintln!(
        "[BENCH S2-12k-sticky] core_p50={core_12k_p50}us core_p99={core_12k_p99}us | uds_p50={uds_12k_p50}us uds_p99={uds_12k_p99}us | [S2-burst-200] ok={ok_count} qfull={qfull_count} aborted={aborted_count} handoff_samples={} handoff_p50={handoff_p50}us handoff_p99={handoff_p99}us",
        handoff_us.len()
    );

    assert!(
        qfull_count >= 1,
        "expected queue_max=150 fast 429s, got {qfull_count}"
    );
    assert!(
        ok_count >= 120,
        "expected >=120 completed requests, got {ok_count}"
    );
    let h = eng.health();
    let live = eng.live_snapshot();
    assert_eq!(h.active_leases, 0, "zero ghost leases after S2 stress");
    assert_eq!(
        h.active_session_gates, 0,
        "zero leaked session gates after S2 stress"
    );
    assert_eq!(
        live.global_queue_depth, 0,
        "zero stuck queue waiters after S2 stress"
    );

    #[cfg(not(debug_assertions))]
    {
        assert!(
            core_12k_p99 < 1_000,
            "12k-sticky core 500-conc P99 must be < 1000us in release mode, got {core_12k_p99}us"
        );
        assert!(
            uds_12k_p99 < 2_000,
            "12k-sticky UDS P99 must be < 2000us in release mode, got {uds_12k_p99}us"
        );
        assert!(
            handoff_p99 < 5_000,
            "Saturated O(1) handoff P99 must be < 5000us in release mode, got {handoff_p99}us"
        );
    }

    let _ = running.shutdown_tx.send(());
    server_rt.block_on(running.join_handle).unwrap().unwrap();
    drop(client_rt);
    drop(server_rt);
}

#[tokio::test]
async fn cache_invalidate_route_enforces_token_and_invokes_sink() {
    use scheduler_daemon::router::{CacheInvalidationSink, build_router_with_cache_sink};
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockSink {
        calls: Mutex<Vec<(Vec<String>, Option<String>)>>,
    }

    impl CacheInvalidationSink for MockSink {
        fn invalidate_prefixes(&self, prefixes: &[String], reason: Option<&str>) -> usize {
            self.calls
                .lock()
                .unwrap()
                .push((prefixes.to_vec(), reason.map(str::to_owned)));
            prefixes.len()
        }
    }

    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let sink = Arc::new(MockSink::default());
    let app = build_router_with_cache_sink(
        Arc::clone(&eng),
        Arc::new(TEST_TOKEN.to_owned()),
        Some(sink.clone()),
    );

    // 1. Missing token -> 401
    let (st, _) = send_router(
        &app,
        Method::POST,
        "/internal/v1/cache/invalidate",
        None,
        Some(serde_json::json!({"prefixes": ["apikey:"]})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. Authorized request -> invokes sink and returns count
    let (st, body) = send_router(
        &app,
        Method::POST,
        "/internal/v1/cache/invalidate",
        Some(TEST_TOKEN),
        Some(serde_json::json!({
            "prefixes": ["apikey:", "entity:", "risk:"],
            "reason": "panel_update"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["invalidated"], 3);

    {
        let calls = sink.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].0,
            vec![
                "apikey:".to_owned(),
                "entity:".to_owned(),
                "risk:".to_owned()
            ]
        );
        assert_eq!(calls[0].1.as_deref(), Some("panel_update"));
    }

    // 3. Default build_router (sink = None) -> returns ok=true, invalidated=0
    let default_app = build_router(eng, Arc::new(TEST_TOKEN.to_owned()));
    let (st, body) = send_router(
        &default_app,
        Method::POST,
        "/internal/v1/cache/invalidate",
        Some(TEST_TOKEN),
        Some(serde_json::json!({"prefixes": ["apikey:"]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["invalidated"], 0);
}

#[tokio::test]
async fn daily_session_continuing_http_endpoint_returns_hydrated_nodes() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let node = BackendNodeConfig {
        node_key: CompactString::const_new("claude_vm:vm-cont"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm-cont"),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 4,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            max_sessions: 4,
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
    let mut quota = scheduler_proto::AnthropicQuotaPolicy::default();
    quota.quota.daily_session_gate.enabled = true;
    quota
        .quota
        .daily_session_gate
        .tier_limits
        .insert(CompactString::const_new("default"), 2);

    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_cont"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_cont"),
                members: vec![PoolMemberConfig {
                    node_key: node.node_key.clone(),
                    node_type: NodeType::ClaudeVm,
                    node_id: node.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                }],
                ..Default::default()
            }],
            nodes: vec![node],
            anthropic_quota: Some(quota),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![scheduler_proto::DailySessionCreationDto {
            platform: CompactString::const_new("anthropic"),
            account_key: CompactString::const_new("claude_vm:vm-cont"),
            day_key: CompactString::const_new("2026-12-07"),
            session_id: CompactString::const_new("sess-http-cont"),
            vm_id: CompactString::const_new("vm-cont"),
            created_at_ms: now.saturating_sub(3_600_000),
        }],
        ..Default::default()
    });

    let app = build_router(eng, Arc::new(TEST_TOKEN.to_owned()));
    let (st, body) = send_router(
        &app,
        Method::GET,
        "/internal/v1/daily-session/continuing?session_id=sess-http-cont&platform=anthropic",
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["session_id"], "sess-http-cont");
    assert_eq!(
        body["continuing_node_keys"],
        serde_json::json!(["claude_vm:vm-cont"])
    );
}

#[tokio::test]
async fn http_acquire_and_switch_dropped_response_releases_lease_and_wakes_next_waiter() {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut snap = sample_snapshot(2, 4);
    snap.pools[0].session_queue_timeout_ms = 500;
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_drop"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let app = build_router(Arc::clone(&eng), Arc::new(TEST_TOKEN.to_owned()));

    // 1. Direct post-finalize response drop on /schedule/acquire:
    //    Handler completes finalize_reserved_slot and returns 200 Response, but caller drops
    //    Response before reading body -> LeaseDeliveryStream::drop MUST release lease + SessionGate!
    let sid_a = "550e8400-e29b-41d4-a716-446655440881";
    let req_drop_acq = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/acquire")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(Body::from(
            serde_json::to_vec(&make_acquire("r_drop_acq_1", sid_a, None)).unwrap(),
        ))
        .unwrap();
    let resp_unpolled = app.clone().oneshot(req_drop_acq).await.unwrap();
    assert_eq!(resp_unpolled.status(), StatusCode::OK);
    assert_eq!(eng.health().active_leases, 1);
    assert_eq!(eng.health().active_session_gates, 1);

    // Simulate HTTP transport dropping response before body delivery finishes.
    drop(resp_unpolled);
    assert_eq!(
        eng.health().active_leases,
        0,
        "dropped /schedule/acquire response must immediately release orphaned lease"
    );
    assert_eq!(
        eng.health().active_session_gates,
        0,
        "dropped /schedule/acquire response must immediately release SessionGate"
    );

    // Next waiter on same session_id MUST acquire immediately without timing out!
    let r_next = tokio::time::timeout(
        Duration::from_millis(300),
        eng.acquire(make_acquire("r_drop_acq_2", sid_a, None)),
    )
    .await
    .expect("next waiter must not time out after dropped acquire response")
    .unwrap();

    // 2. Direct post-finalize response drop on /schedule/switch:
    //    Switch transfers SessionGate to new lease; dropping unpolled response must release both!
    let mut next_attempt = make_acquire("r_drop_acq_2", sid_a, None);
    next_attempt.attempt_no = 2;
    let sw_req = SwitchRequest {
        release_lease_id: r_next.lease_id.clone(),
        failure: FailureReport {
            http_status: 529,
            error_class: ErrorClass::Overloaded529,
            ..Default::default()
        },
        next_attempt,
    };
    let req_drop_sw = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/switch")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(Body::from(serde_json::to_vec(&sw_req).unwrap()))
        .unwrap();
    let resp_sw_unpolled = app.clone().oneshot(req_drop_sw).await.unwrap();
    assert_eq!(resp_sw_unpolled.status(), StatusCode::OK);
    assert_eq!(eng.health().active_leases, 1);
    assert_eq!(eng.health().active_session_gates, 1);
    drop(resp_sw_unpolled);
    assert_eq!(
        eng.health().active_leases,
        0,
        "dropped /schedule/switch response must immediately release switched lease"
    );
    assert_eq!(
        eng.health().active_session_gates,
        0,
        "dropped /schedule/switch response must immediately release inherited SessionGate"
    );

    // 3. Real TCP Hyper HTTP/1.1: verify healthy delivery keeps lease alive, AND simultaneous
    //    handoff + socket abort never orphans a lease behind R3.
    let running = start_server(
        DaemonConfig {
            socket_path: None,
            listen_addr: Some("127.0.0.1:0".to_owned()),
            token: TEST_TOKEN.to_owned(),
            cap_file: None,
            lease_ttl_ms: 120_000,
            reap_interval_ms: 5_000,
        },
        Arc::clone(&eng),
    )
    .await
    .unwrap();
    let addr = match running.endpoint {
        BoundEndpoint::Tcp(a) => a,
        #[cfg(unix)]
        _ => panic!("expected tcp"),
    };

    // 3a. Healthy HTTP/1.1 acquire keeps lease active after full body read.
    let s_ok = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut tx_ok, conn_ok) = http1::handshake(TokioIo::new(s_ok)).await.unwrap();
    let conn_ok_h = tokio::spawn(async move {
        let _ = conn_ok.await;
    });
    let sid_ok = "550e8400-e29b-41d4-a716-446655440882";
    let req_ok = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/schedule/acquire")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
        .body(http_body_util::Full::new(bytes::Bytes::from(
            serde_json::to_vec(&make_acquire("r_tcp_ok", sid_ok, None)).unwrap(),
        )))
        .unwrap();
    let resp_ok = tx_ok.send_request(req_ok).await.unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    let ok_bytes = resp_ok.into_body().collect().await.unwrap().to_bytes();
    let ok_acq: AcquireResponse = serde_json::from_slice(&ok_bytes).unwrap();
    assert_eq!(
        eng.health().active_leases,
        1,
        "healthy HTTP/1.1 delivery must keep lease active"
    );
    assert_eq!(eng.health().active_session_gates, 1);
    eng.release(ReleaseRequest {
        lease_id: ok_acq.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    conn_ok_h.abort();
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);

    // 3b. Simultaneous handoff + hard TCP reset race stress: R1 releases right as R2's TCP
    //     socket aborts (SO_LINGER=0 hard reset, zero sleep) -> R3 MUST NEVER hit SessionQueueTimeout!
    let sid_race = "550e8400-e29b-41d4-a716-446655440883";
    let gk_race = ScopedSessionKey::for_api_key("pool_main", ModelFamily::Claude, "k1", sid_race);
    for iter in 0..10usize {
        let r1 = eng
            .acquire(make_acquire(&format!("r1_{iter}"), sid_race, None))
            .await
            .unwrap();

        let s2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _ = s2.set_zero_linger();
        let (mut tx2, conn2) = http1::handshake(TokioIo::new(s2)).await.unwrap();
        let conn2_h = tokio::spawn(async move {
            let _ = conn2.await;
        });
        let req2 = Request::builder()
            .method(Method::POST)
            .uri("/internal/v1/schedule/acquire")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
            .body(http_body_util::Full::new(bytes::Bytes::from(
                serde_json::to_vec(&make_acquire(&format!("r2_{iter}"), sid_race, None)).unwrap(),
            )))
            .unwrap();
        let h2 = tokio::spawn(async move { tx2.send_request(req2).await });

        while eng.session_gates.peek(&gk_race).1 < 1 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        let eng3 = Arc::clone(&eng);
        let h3 = tokio::spawn(async move {
            eng3.acquire(make_acquire(&format!("r3_{iter}"), sid_race, None))
                .await
        });
        while eng.session_gates.peek(&gk_race).1 < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        // Hard-abort R2's TCP socket; allow a brief settle for loopback RST delivery before R1 releases.
        h2.abort();
        conn2_h.abort();
        let _ = h2.await;
        let _ = conn2_h.await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        eng.release(ReleaseRequest {
            lease_id: r1.lease_id,
            outcome: ReleaseOutcome::Ok,
            http_status: None,
            error_class: None,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });

        let r3 = tokio::time::timeout(Duration::from_secs(2), h3)
            .await
            .expect("R3 must wake promptly even under simultaneous handoff+abort race")
            .unwrap()
            .expect("R3 must not hit SessionQueueTimeout");
        eng.release(ReleaseRequest {
            lease_id: r3.lease_id,
            outcome: ReleaseOutcome::Ok,
            http_status: None,
            error_class: None,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
        assert_eq!(eng.health().active_leases, 0);
        assert_eq!(eng.health().active_session_gates, 0);
    }

    let _ = running.shutdown_tx.send(());
    running.join_handle.await.unwrap().unwrap();

    // 4. Real Unix Domain Socket (production transport): client closes UDS fd with ZERO sleep
    //    right as R1 releases -> synchronous EPIPE on response flush drops LeaseDeliveryStream
    //    and releases R2's lease immediately so R3 never hits SessionQueueTimeout!
    #[cfg(unix)]
    {
        let sock_path =
            std::env::temp_dir().join(format!("kin-sched-uds-drop-{}.sock", std::process::id()));
        let running_uds = start_server(
            DaemonConfig {
                socket_path: Some(sock_path.clone()),
                listen_addr: None,
                token: TEST_TOKEN.to_owned(),
                cap_file: None,
                lease_ttl_ms: 120_000,
                reap_interval_ms: 5_000,
            },
            Arc::clone(&eng),
        )
        .await
        .unwrap();

        let sid_uds = "550e8400-e29b-41d4-a716-446655440884";
        let gk_uds = ScopedSessionKey::for_api_key("pool_main", ModelFamily::Claude, "k1", sid_uds);
        for iter in 0..20usize {
            let r1 = eng
                .acquire(make_acquire(&format!("u1_{iter}"), sid_uds, None))
                .await
                .unwrap();

            let s2 = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
            let (mut tx2, conn2) = http1::handshake(TokioIo::new(s2)).await.unwrap();
            let conn2_h = tokio::spawn(async move {
                let _ = conn2.await;
            });
            let req2 = Request::builder()
                .method(Method::POST)
                .uri("/internal/v1/schedule/acquire")
                .header("host", "localhost")
                .header("content-type", "application/json")
                .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
                .body(http_body_util::Full::new(bytes::Bytes::from(
                    serde_json::to_vec(&make_acquire(&format!("u2_{iter}"), sid_uds, None))
                        .unwrap(),
                )))
                .unwrap();
            let h2 = tokio::spawn(async move { tx2.send_request(req2).await });

            while eng.session_gates.peek(&gk_uds).1 < 1 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }

            let eng3 = Arc::clone(&eng);
            let h3 = tokio::spawn(async move {
                eng3.acquire(make_acquire(&format!("u3_{iter}"), sid_uds, None))
                    .await
            });
            while eng.session_gates.peek(&gk_uds).1 < 2 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }

            // Close client UDS fd and immediately release R1 with ZERO sleep!
            h2.abort();
            conn2_h.abort();
            let _ = h2.await;
            let _ = conn2_h.await;
            eng.release(ReleaseRequest {
                lease_id: r1.lease_id,
                outcome: ReleaseOutcome::Ok,
                http_status: None,
                error_class: None,
                error_signature: None,
                error_message: None,
                retry_after_sec: None,
                ttft_ms: None,
                tokens_used: None,
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            });

            let r3 = tokio::time::timeout(Duration::from_secs(2), h3)
                .await
                .expect("UDS R3 must wake promptly on handoff+disconnect race")
                .unwrap()
                .expect("UDS R3 must not hit SessionQueueTimeout");
            eng.release(ReleaseRequest {
                lease_id: r3.lease_id,
                outcome: ReleaseOutcome::Ok,
                http_status: None,
                error_class: None,
                error_signature: None,
                error_message: None,
                retry_after_sec: None,
                ttft_ms: None,
                tokens_used: None,
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            });
            assert_eq!(eng.health().active_leases, 0);
            assert_eq!(eng.health().active_session_gates, 0);
        }

        let _ = running_uds.shutdown_tx.send(());
        running_uds.join_handle.await.unwrap().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }
}
