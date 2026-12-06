use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::routing::{get, post};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::stream;
#[cfg(unix)]
use gateway_bin::start_embedded_scheduler_uds;
use gateway_bin::{
    DataplaneMode, GatewayConfig, GatewayHttpState, GatewayRole, HandoverCoordinator,
    WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{
    DbBackend, LogSink, SqliteStore, StoreDatabase, StoreError, hmac_sha256_hex,
    resolve_api_key_hash_secret,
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
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tower::ServiceExt;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "kin-gw-e2e-{prefix}-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

async fn seed_e2e_sqlite(sqlite: &Arc<SqliteStore>, raw_api_key: &str, upstream_base_url: &str) {
    let secret = resolve_api_key_hash_secret(None);
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_api_key.as_bytes());
    let url = upstream_base_url.to_owned();
    sqlite
        .write(move |conn| {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS settings (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL,
                    updated_at TEXT
                );
                CREATE TABLE IF NOT EXISTS users (
                    id TEXT PRIMARY KEY,
                    email TEXT NOT NULL,
                    username TEXT NOT NULL,
                    password_hash TEXT NOT NULL DEFAULT '',
                    role TEXT NOT NULL DEFAULT 'user',
                    status TEXT NOT NULL DEFAULT 'active',
                    deleted_at TEXT
                );
                CREATE TABLE IF NOT EXISTS groups (
                    id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    rate_multiplier REAL NOT NULL DEFAULT 1.0,
                    deleted_at TEXT
                );
                INSERT OR IGNORE INTO groups (id, name, rate_multiplier) VALUES (1, 'coding', 1.0);
                CREATE TABLE IF NOT EXISTS api_keys (
                    id TEXT PRIMARY KEY,
                    name TEXT,
                    key TEXT UNIQUE NOT NULL,
                    status TEXT DEFAULT 'active',
                    max_concurrency INTEGER DEFAULT 4,
                    quota_requests INTEGER DEFAULT 0,
                    quota_requests_used INTEGER DEFAULT 0,
                    rpm INTEGER DEFAULT 0,
                    expires_at TEXT,
                    created_at TEXT,
                    updated_at TEXT,
                    last_used_at TEXT,
                    requests INTEGER DEFAULT 0,
                    tokens_in INTEGER DEFAULT 0,
                    tokens_out INTEGER DEFAULT 0,
                    key_hash TEXT,
                    cache_read_tokens INTEGER DEFAULT 0,
                    cache_creation_tokens INTEGER DEFAULT 0,
                    category TEXT NOT NULL DEFAULT 'oauth',
                    user_id TEXT,
                    group_id INTEGER DEFAULT 1,
                    quota REAL NOT NULL DEFAULT 0,
                    quota_used REAL NOT NULL DEFAULT 0,
                    rate_limit_5h REAL NOT NULL DEFAULT 0,
                    rate_limit_1d REAL NOT NULL DEFAULT 0,
                    rate_limit_7d REAL NOT NULL DEFAULT 0,
                    usage_5h REAL NOT NULL DEFAULT 0,
                    usage_1d REAL NOT NULL DEFAULT 0,
                    usage_7d REAL NOT NULL DEFAULT 0,
                    window_5h_start TEXT,
                    window_1d_start TEXT,
                    window_7d_start TEXT,
                    deleted_at TEXT,
                    group_type TEXT NOT NULL DEFAULT 'all',
                    allowed_vms TEXT NOT NULL DEFAULT '[]',
                    vm_pool_id TEXT,
                    allowed_models TEXT NOT NULL DEFAULT '[]'
                );
                CREATE TABLE IF NOT EXISTS api_key_pool_bindings (
                    api_key_id TEXT NOT NULL,
                    pool_id TEXT NOT NULL,
                    is_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (api_key_id, pool_id)
                );
                CREATE TABLE IF NOT EXISTS api_endpoints (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL DEFAULT '',
                    disabled INTEGER NOT NULL DEFAULT 0,
                    base_url TEXT NOT NULL,
                    headers_json TEXT,
                    priority INTEGER NOT NULL DEFAULT 0,
                    protocol TEXT NOT NULL DEFAULT 'anthropic',
                    body_policy TEXT NOT NULL DEFAULT 'caller',
                    created_at TEXT
                );
                CREATE TABLE IF NOT EXISTS api_endpoint_keys (
                    id TEXT PRIMARY KEY,
                    endpoint_id TEXT NOT NULL,
                    api_key TEXT NOT NULL,
                    proxy_url TEXT,
                    disabled INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT
                );
                CREATE TABLE IF NOT EXISTS api_endpoint_models (
                    id TEXT PRIMARY KEY,
                    endpoint_id TEXT NOT NULL,
                    sort INTEGER NOT NULL DEFAULT 0,
                    upstream_name TEXT NOT NULL,
                    alias TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS usage_logs (
                    id TEXT PRIMARY KEY,
                    request_id TEXT UNIQUE,
                    created_at TEXT NOT NULL,
                    log_mode TEXT,
                    method TEXT,
                    path TEXT,
                    protocol TEXT,
                    model TEXT,
                    stream INTEGER,
                    status INTEGER,
                    duration_ms INTEGER,
                    api_key_kind TEXT,
                    api_key_id TEXT,
                    vm_id TEXT,
                    account_id TEXT,
                    workspace TEXT,
                    input_tokens INTEGER,
                    output_tokens INTEGER,
                    error_code TEXT,
                    error_message TEXT,
                    user_agent TEXT,
                    ip_address TEXT,
                    api_key_presented TEXT,
                    has_tools INTEGER,
                    via TEXT,
                    cache_read_tokens INTEGER,
                    cache_creation_tokens INTEGER,
                    cache_creation_5m_tokens INTEGER,
                    cache_creation_1h_tokens INTEGER,
                    requested_model TEXT,
                    upstream_model TEXT,
                    model_mismatch INTEGER,
                    first_token_ms INTEGER,
                    first_byte_ms INTEGER,
                    generation_ms INTEGER,
                    stop_reason TEXT,
                    attempt_count INTEGER,
                    final_state TEXT,
                    final_account_id TEXT,
                    usage_account_id TEXT,
                    input_cost REAL,
                    output_cost REAL,
                    cache_read_cost REAL,
                    cache_creation_cost REAL,
                    web_search_requests INTEGER,
                    web_search_cost REAL,
                    total_cost REAL,
                    pricing_model TEXT,
                    price_source TEXT,
                    price_version TEXT,
                    user_id TEXT,
                    group_id INTEGER,
                    actual_cost REAL,
                    rate_multiplier REAL,
                    service_tier TEXT,
                    upstream_service_tier TEXT,
                    speed TEXT,
                    long_context INTEGER,
                    session_id TEXT,
                    outbound_session_id TEXT,
                    scheduler_session_id TEXT,
                    reasoning_effort TEXT,
                    inbound_device_id TEXT,
                    upstream_status INTEGER,
                    upstream_400_message TEXT,
                    intercept TEXT,
                    jev_state TEXT,
                    vm_owner_user_id TEXT,
                    image_model TEXT,
                    image_usage TEXT,
                    image_input_tokens INTEGER,
                    image_output_tokens INTEGER,
                    image_cost REAL,
                    advisor_usage TEXT,
                    advisor_cost REAL,
                    upstream_type TEXT,
                    error_details TEXT
                );
                CREATE TABLE IF NOT EXISTS request_attempts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    request_id TEXT NOT NULL,
                    attempt_no INTEGER NOT NULL,
                    vm_id TEXT,
                    account_id TEXT,
                    model TEXT,
                    selection_reason TEXT,
                    selection_notes_json TEXT,
                    started_at TEXT NOT NULL,
                    completed_at TEXT,
                    upstream_status INTEGER,
                    error_scope TEXT,
                    action TEXT,
                    cooldown_until INTEGER,
                    downstream_committed INTEGER NOT NULL DEFAULT 0,
                    terminal_state TEXT,
                    usage_json TEXT,
                    wait_ms INTEGER,
                    ttft_ms INTEGER,
                    latency_ms INTEGER,
                    queue_wait_ms INTEGER,
                    scheduling_ms INTEGER,
                    error_code TEXT,
                    upstream_type TEXT,
                    error_details_json TEXT,
                    hop_request_id TEXT,
                    provider_run_id TEXT,
                    provider_turn_id TEXT,
                    provider_attempt_id INTEGER,
                    provider_request_id TEXT,
                    UNIQUE(request_id, attempt_no)
                );
                CREATE TABLE IF NOT EXISTS request_log_debug (
                    request_id TEXT PRIMARY KEY,
                    ts TEXT NOT NULL,
                    record_json TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS refusal_guards (
                    fingerprint TEXT PRIMARY KEY,
                    model TEXT NOT NULL DEFAULT '',
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count INTEGER NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    error_message TEXT,
                    preview TEXT,
                    status TEXT NOT NULL DEFAULT 'active',
                    expires_at TEXT,
                    minhash_sig TEXT
                );
                CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                    device_id_hash TEXT PRIMARY KEY,
                    reason TEXT,
                    expires_at TEXT,
                    created_at TEXT,
                    updated_at TEXT,
                    offense_count INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE IF NOT EXISTS refusal_session_blocks (
                    session_id_hash TEXT PRIMARY KEY,
                    reason TEXT,
                    expires_at TEXT,
                    created_at TEXT,
                    updated_at TEXT,
                    offense_count INTEGER NOT NULL DEFAULT 0
                );
                "#,
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, group_id) VALUES (?1, 'e2e', ?2, ?3, 'active', 4, 1)",
                ("ak_e2e_1", "sk-e2e-redacted", key_hash.as_str()),
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default) VALUES ('ak_e2e_1', '__virtual_claude__', 1)",
                (),
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO api_endpoints (id, name, disabled, base_url, protocol, body_policy) VALUES ('ep1', 'Mock Anthropic', 0, ?1, 'anthropic', 'caller')",
                (url.as_str(),),
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, disabled) VALUES ('epk1', 'ep1', 'sk-ant-upstream', 0)",
                (),
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("seed sqlite schema");
}

#[cfg(unix)]
#[tokio::test]
async fn wired_anthropic_dataplane_e2e_auth_dispatch_quota_logs_and_cache_invalidate() {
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

    // 2. Open fully wired Phase 1 runtime & seed SQLite
    let raw_key = "sk-e2e-live-key-001";
    let sock_path = data_dir.join("run").join("scheduler.sock");
    let token = "tok_e2e_secret".to_owned();
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Sqlite,
        dataplane_mode: DataplaneMode::Anthropic,
        scheduler_socket: sock_path.clone(),
        scheduler_cap_file: data_dir.join("run").join("scheduler.cap.json"),
        scheduler_token_file: data_dir.join("run").join("scheduler.token"),
        internal_token: token.clone(),
        manage_node: false,
        ..Default::default()
    };

    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");
    let sqlite = match &wired.store.db {
        StoreDatabase::Sqlite(s) => Arc::clone(s),
        StoreDatabase::Postgres(_) => panic!("expected sqlite"),
    };
    seed_e2e_sqlite(&sqlite, raw_key, &format!("http://{up_addr}")).await;
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .expect("refresh api endpoints");
    wired.store.risk.refresh_all().await.expect("refresh risk");

    // 3. Bootstrap SchedulerEngine with `api_endpoint:ep1` and mount UDS scheduler host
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
    });

    let uds_host = start_embedded_scheduler_uds(
        Arc::clone(&engine),
        sock_path.clone(),
        Some(cfg.scheduler_token_file.clone()),
        Some(cfg.scheduler_cap_file.clone()),
        token.clone(),
        Some(Arc::clone(&wired.cache_sink)),
        5_000,
    )
    .await
    .expect("start UDS scheduler");

    // 4. Dispatch real `POST /v1/messages` through `gateway-bin` in `DataplaneMode::Anthropic`
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    );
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

    // 6. Drain LogSink & Billing -> verify SQLite persistence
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
    ) = sqlite
        .read(|conn| {
            let (uc, tc, ac, ps): (i64, f64, f64, Option<String>) = conn
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(total_cost), 0.0), COALESCE(SUM(actual_cost), 0.0), MAX(price_source) FROM usage_logs WHERE request_id = 'req_e2e_native_001'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
            let (kr, ku): (i64, f64) = conn
                .query_row(
                    "SELECT requests, quota_used FROM api_keys WHERE id = 'ak_e2e_1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok((uc, tc, ac, ps, kr, ku))
        })
        .await
        .unwrap();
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

    // 7. Verify UDS `POST /internal/v1/cache/invalidate` clears L1 cache
    let uds_stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(uds_stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let inv_req = http::Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/cache/invalidate")
        .header("host", "localhost")
        .header("x-kin-internal-token", &token)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"prefixes":["apikey:"],"reason":"e2e"}"#))
        .unwrap();
    let inv_resp = sender.send_request(inv_req).await.unwrap();
    assert_eq!(inv_resp.status(), StatusCode::OK);
    let inv_json: Value =
        serde_json::from_slice(&inv_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(inv_json["ok"], true);
    assert!(
        inv_json["invalidated"].as_u64().unwrap_or(0) >= 1,
        "expected cached apikey entry invalidated, got {inv_json}"
    );

    uds_host.shutdown().await;
    up_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn real_kin_gateway_binary_mode_off_proxy_uds_and_bluegreen_signals() {
    let tmp = TempDir::new("real-bin");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    // 1. Mock hosted Node HTTP backend
    let mock_node = Router::new().route(
        "/api/panel/ping",
        get(|| async { Json(json!({ "ok": true, "from": "mock_node" })) }),
    );
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_port = node_listener.local_addr().unwrap().port();
    let node_task = tokio::spawn(async move {
        let _ = axum::serve(node_listener, mock_node).await;
    });

    // Reserve a free port for kin-gateway
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_port = probe.local_addr().unwrap().port();
    drop(probe);

    let sock_path = data_dir.join("run").join("scheduler.sock");
    let token = "tok_real_bin_123";

    let mut child = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
        .env("HOST", "127.0.0.1")
        .env("PORT", gw_port.to_string())
        .env("KIN_NODE_INTERNAL_PORT", node_port.to_string())
        .env("KIN_PROJECT_ROOT", &tmp.path)
        .env("KIN_DATA_DIR", &data_dir)
        .env("KIN_SCHEDULER_SOCK", &sock_path)
        .env("KIN_SCHEDULER_TOKEN", token)
        .env("KIN_RUST_DATAPLANE_MODE", "off")
        .env("KIN_GATEWAY_MANAGE_NODE", "0")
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

    // Reverse proxy to mock Node works
    let p_resp: Value = client
        .get(format!("{base}/api/panel/ping"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p_resp["from"], "mock_node");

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

    // UDS `/internal/v1/cache/invalidate` works
    let uds = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(uds))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let u_resp = sender
        .send_request(
            http::Request::builder()
                .method(Method::POST)
                .uri("/internal/v1/cache/invalidate")
                .header("host", "localhost")
                .header("x-kin-internal-token", token)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prefixes":["apikey:"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(u_resp.status(), StatusCode::OK);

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

    node_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn anthropic_dataplane_enforces_inbound_gates_quota_and_streaming_concurrency() {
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
        db_driver: DbBackend::Sqlite,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");
    let sqlite = match &wired.store.db {
        StoreDatabase::Sqlite(s) => Arc::clone(s),
        StoreDatabase::Postgres(_) => panic!("expected sqlite"),
    };
    seed_e2e_sqlite(&sqlite, raw_key, &format!("http://{up_addr}")).await;
    let secret = resolve_api_key_hash_secret(None);
    let disabled_hash = hmac_sha256_hex(secret.as_bytes(), disabled_key.as_bytes());
    sqlite
        .write(move |conn| {
            conn.execute(
                "UPDATE api_keys SET max_concurrency = 1 WHERE id = 'ak_e2e_1'",
                (),
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, group_id) VALUES ('ak_disabled', 'dis', 'sk-dis-redacted', ?1, 'disabled', 2, 1)",
                (disabled_hash.as_str(),),
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    engine.bootstrap(BootstrapRequest {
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
    });

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    );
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

    // 2. Blocked client (OpenClaw tool) -> 403 blocked_client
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
    assert_eq!(blk_json["error"]["code"], "blocked_client");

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
    assert_eq!(
        handover.in_flight_count(),
        0,
        "InflightGuard must release after SSE EOF"
    );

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
    assert_eq!(handover.in_flight_count(), 0);

    wired.stop_background_jobs();
    up_task.abort();
}

fn gated_sse_body(rx: tokio::sync::watch::Receiver<bool>) -> Body {
    let s = stream::unfold((0u8, rx), |(step, mut rx)| async move {
        match step {
            0 => Some((
                Ok::<Bytes, Infallible>(Bytes::from_static(
                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_c1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                )),
                (1, rx),
            )),
            1 => {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                Some((
                    Ok::<Bytes, Infallible>(Bytes::from_static(
                        b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )),
                    (2, rx),
                ))
            }
            _ => None,
        }
    });
    Body::from_stream(s)
}

#[cfg(unix)]
#[tokio::test]
async fn shadow_mode_runs_parity_and_forwards_streaming_response_to_node() {
    let tmp = TempDir::new("shadow-mode");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"compatibility":{"blocked_clients":{"openclaw":true}}}"#,
    )
    .unwrap();

    let mock_node = Router::new().route(
        "/v1/messages",
        post(|body: Bytes| async move {
            let echoed = String::from_utf8_lossy(&body).into_owned();
            let chunks = vec![Ok::<Bytes, Infallible>(Bytes::from(format!(
                "event: node_shadow_ok\ndata: {echoed}\n\n"
            )))];
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                )],
                Body::from_stream(stream::iter(chunks)),
            )
        }),
    );
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = node_listener.local_addr().unwrap();
    let node_task = tokio::spawn(async move {
        let _ = axum::serve(node_listener, mock_node).await;
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let raw_key = "sk-e2e-shadow-key";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Sqlite,
        dataplane_mode: DataplaneMode::Shadow,
        manage_node: false,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    let sqlite = match &wired.store.db {
        StoreDatabase::Sqlite(s) => Arc::clone(s),
        StoreDatabase::Postgres(_) => panic!("expected sqlite"),
    };
    seed_e2e_sqlite(&sqlite, raw_key, "http://127.0.0.1:1").await;

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Shadow,
        node_addr.to_string(),
        Some(wired.dataplane.clone()),
    );
    let app = build_gateway_router(state);

    let payload = r#"{"model":"claude-sonnet-4-6","stream":true,"messages":[{"role":"user","content":"shadow check"}]}"#;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(text.contains("node_shadow_ok"));
    assert!(text.contains(payload));
    assert_eq!(handover.in_flight_count(), 0);

    // Let background shadow task finish cleanly
    tokio::time::sleep(Duration::from_millis(50)).await;
    wired.stop_background_jobs();
    node_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn wave4_usd_quota_sync_flush_pool_whitelist_allowed_models_and_internal_frame_strip() {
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
        db_driver: DbBackend::Sqlite,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");
    // Stop periodic billing flusher so SQLite update can ONLY happen via force_sync_flush!
    wired.stop_background_jobs();

    let sqlite = match &wired.store.db {
        StoreDatabase::Sqlite(s) => Arc::clone(s),
        StoreDatabase::Postgres(_) => panic!("expected sqlite"),
    };
    seed_e2e_sqlite(&sqlite, raw_key, &format!("http://{up_addr}")).await;
    // Configure tight USD quota ($0.0005 < 120 in + 42 out Sonnet cost $0.00099) & allowed_models
    sqlite
        .write(|conn| {
            conn.execute(
                "UPDATE api_keys SET quota = 0.0005, quota_used = 0.0, allowed_models = '[\"claude-sonnet-4-6\"]' WHERE id = 'ak_e2e_1'",
                (),
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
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
    });

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    );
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

    // Verify immediate SQLite persistence WITHOUT calling `drain_billing()`!
    let persisted_quota_used: f64 = sqlite
        .read(|conn| {
            conn.query_row(
                "SELECT quota_used FROM api_keys WHERE id = 'ak_e2e_1'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StoreError::Database(e.to_string()))
        })
        .await
        .unwrap();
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
}
