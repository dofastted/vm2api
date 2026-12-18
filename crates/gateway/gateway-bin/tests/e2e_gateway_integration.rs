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
    DataplaneMode, DataplanePlatforms, GatewayConfig, GatewayHttpState, GatewayRole,
    HandoverCoordinator, WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{
    AuthStore, CacheInvalidator, DbBackend, FleetSnapshotStore, LogSink, PgPool, build_pg_pool,
    hmac_sha256_hex, resolve_api_key_hash_secret,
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

fn test_pg_url() -> Option<String> {
    ["TEST_PG_URL", "VM2API_TEST_PG_URL"].iter().find_map(|k| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

struct TestPg {
    base_url: String,
    schema: String,
    url: String,
    pool: PgPool,
}

impl TestPg {
    async fn open(tag: &str) -> Option<Self> {
        let base_url = test_pg_url()?;
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let clean: String = tag
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(14)
            .collect();
        let schema = format!(
            "e2e_{clean}_{}_{}_{n}",
            std::process::id(),
            nanos % 1_000_000
        );
        let admin = build_pg_pool(&base_url, 2).expect("build admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create isolated e2e schema");
        drop(client);
        admin.close();

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let pool = build_pg_pool(&url, 2).expect("build e2e test pg pool");
        Some(Self {
            base_url,
            schema,
            url,
            pool,
        })
    }

    async fn cleanup(self) {
        self.pool.close();
        if let Ok(admin) = build_pg_pool(&self.base_url, 2) {
            if let Ok(client) = admin.get().await {
                let _ = client
                    .batch_execute(&format!(
                        "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                        self.schema
                    ))
                    .await;
            }
            admin.close();
        }
    }
}

async fn seed_e2e_pg(pool: &PgPool, raw_api_key: &str, upstream_base_url: &str) {
    let secret = resolve_api_key_hash_secret(None);
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_api_key.as_bytes());
    let client = pool.get().await.expect("get pg client for e2e seed");
    client
        .batch_execute(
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
                concurrency INTEGER NOT NULL DEFAULT 0,
                deleted_at TEXT
            );
            CREATE TABLE IF NOT EXISTS groups (
                id BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                rate_multiplier DOUBLE PRECISION NOT NULL DEFAULT 1.0,
                deleted_at TEXT
            );
            INSERT INTO groups (id, name, rate_multiplier) VALUES (1, 'coding', 1.0)
            ON CONFLICT (id) DO NOTHING;
            CREATE TABLE IF NOT EXISTS api_keys (
                id TEXT PRIMARY KEY,
                name TEXT,
                key TEXT UNIQUE NOT NULL,
                status TEXT DEFAULT 'active',
                max_concurrency INTEGER DEFAULT 4,
                quota_requests BIGINT DEFAULT 0,
                quota_requests_used BIGINT DEFAULT 0,
                rpm INTEGER DEFAULT 0,
                expires_at TEXT,
                created_at TEXT,
                updated_at TEXT,
                last_used_at TEXT,
                requests BIGINT DEFAULT 0,
                tokens_in BIGINT DEFAULT 0,
                tokens_out BIGINT DEFAULT 0,
                key_hash TEXT,
                cache_read_tokens BIGINT DEFAULT 0,
                cache_creation_tokens BIGINT DEFAULT 0,
                category TEXT NOT NULL DEFAULT 'oauth',
                user_id TEXT,
                group_id BIGINT DEFAULT 1,
                quota DOUBLE PRECISION NOT NULL DEFAULT 0,
                quota_used DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_5h DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_1d DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_7d DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_5h DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_1d DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_7d DOUBLE PRECISION NOT NULL DEFAULT 0,
                window_5h_start TEXT,
                window_1d_start TEXT,
                window_7d_start TEXT,
                deleted_at TEXT,
                group_type TEXT NOT NULL DEFAULT 'all',
                allowed_vms TEXT NOT NULL DEFAULT '[]',
                vm_pool_id TEXT,
                allowed_models TEXT NOT NULL DEFAULT '[]',
                owner_id TEXT,
                permission_tier TEXT NOT NULL DEFAULT 'platform',
                default_pool_id TEXT,
                pool_binding_mode TEXT NOT NULL DEFAULT 'legacy_scope',
                allowed_endpoints TEXT NOT NULL DEFAULT '[]',
                allowed_gemini_envs TEXT NOT NULL DEFAULT '[]',
                api_endpoint_id TEXT,
                key_prefix TEXT,
                key_suffix TEXT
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
                prefix TEXT,
                base_url TEXT NOT NULL,
                headers_json TEXT,
                disable_cooling INTEGER NOT NULL DEFAULT 0,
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
                cooldown_until TEXT,
                created_at TEXT
            );
            CREATE TABLE IF NOT EXISTS vm_daily_session_creations (
                platform TEXT NOT NULL,
                account_key TEXT NOT NULL,
                day_key TEXT NOT NULL,
                session_id TEXT NOT NULL,
                vm_id TEXT NOT NULL,
                created_at BIGINT NOT NULL,
                PRIMARY KEY (platform, account_key, day_key, session_id)
            );
            CREATE TABLE IF NOT EXISTS scheduler_sticky_bindings (
                scope_kind TEXT NOT NULL,
                pool_id TEXT NOT NULL,
                model_family TEXT NOT NULL,
                identity_id TEXT NOT NULL,
                node_type TEXT NOT NULL,
                node_id TEXT NOT NULL,
                machine_id TEXT,
                stood_in INTEGER NOT NULL DEFAULT 0,
                bound_at_ms BIGINT NOT NULL,
                last_seen_ms BIGINT NOT NULL,
                expires_at_ms BIGINT NOT NULL,
                hits BIGINT NOT NULL DEFAULT 1,
                generation BIGINT NOT NULL DEFAULT 1,
                PRIMARY KEY (scope_kind, pool_id, model_family, identity_id)
            );
            CREATE TABLE IF NOT EXISTS scheduler_node_penalties (
                node_type TEXT NOT NULL,
                node_id TEXT NOT NULL,
                model_scope TEXT NOT NULL,
                reason TEXT NOT NULL,
                cooldown_until_ms BIGINT NOT NULL,
                ladder_step INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT,
                PRIMARY KEY (node_type, node_id, model_scope)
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
                duration_ms BIGINT,
                api_key_kind TEXT,
                api_key_id TEXT,
                vm_id TEXT,
                account_id TEXT,
                workspace TEXT,
                input_tokens BIGINT,
                output_tokens BIGINT,
                error_code TEXT,
                error_message TEXT,
                user_agent TEXT,
                ip_address TEXT,
                api_key_presented TEXT,
                has_tools INTEGER,
                via TEXT,
                cache_read_tokens BIGINT,
                cache_creation_tokens BIGINT,
                cache_creation_5m_tokens BIGINT,
                cache_creation_1h_tokens BIGINT,
                requested_model TEXT,
                upstream_model TEXT,
                model_mismatch INTEGER,
                first_token_ms BIGINT,
                first_byte_ms BIGINT,
                generation_ms BIGINT,
                stop_reason TEXT,
                attempt_count INTEGER,
                final_state TEXT,
                final_account_id TEXT,
                usage_account_id TEXT,
                input_cost DOUBLE PRECISION,
                output_cost DOUBLE PRECISION,
                cache_read_cost DOUBLE PRECISION,
                cache_creation_cost DOUBLE PRECISION,
                web_search_requests INTEGER,
                web_search_cost DOUBLE PRECISION,
                total_cost DOUBLE PRECISION,
                pricing_model TEXT,
                price_source TEXT,
                price_version TEXT,
                user_id TEXT,
                group_id BIGINT,
                actual_cost DOUBLE PRECISION,
                rate_multiplier DOUBLE PRECISION,
                service_tier TEXT,
                upstream_service_tier TEXT,
                speed TEXT,
                long_context INTEGER,
                session_id TEXT,
                outbound_session_id TEXT,
                scheduler_session_id TEXT,
                reasoning_effort TEXT,
                actual_reasoning_effort TEXT,
                inbound_device_id TEXT,
                upstream_status INTEGER,
                upstream_400_message TEXT,
                intercept TEXT,
                jev_state TEXT,
                vm_owner_user_id TEXT,
                image_model TEXT,
                image_usage TEXT,
                image_input_tokens BIGINT,
                image_output_tokens BIGINT,
                image_cost DOUBLE PRECISION,
                advisor_usage TEXT,
                advisor_cost DOUBLE PRECISION,
                upstream_type TEXT,
                error_details TEXT
            );
            CREATE TABLE IF NOT EXISTS request_attempts (
                id BIGSERIAL PRIMARY KEY,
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
                cooldown_until BIGINT,
                downstream_committed INTEGER NOT NULL DEFAULT 0,
                terminal_state TEXT,
                usage_json TEXT,
                wait_ms BIGINT,
                ttft_ms BIGINT,
                latency_ms BIGINT,
                queue_wait_ms BIGINT,
                scheduling_ms BIGINT,
                error_code TEXT,
                upstream_type TEXT,
                error_details_json TEXT,
                hop_request_id TEXT,
                provider_run_id TEXT,
                provider_turn_id TEXT,
                provider_attempt_id BIGINT,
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
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                error_message TEXT,
                preview TEXT,
                expires_at TEXT,
                signature TEXT
            );
            CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                device_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                fingerprint TEXT,
                reason TEXT,
                subject_kind TEXT NOT NULL DEFAULT 'device',
                identity_value TEXT,
                session_id TEXT,
                violations INTEGER NOT NULL DEFAULT 1,
                expires_at TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_device_aliases (
                alias_key TEXT PRIMARY KEY,
                device_key TEXT NOT NULL REFERENCES refusal_device_blocks(device_id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS refusal_session_blocks (
                session_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                account_id TEXT,
                model TEXT,
                preview TEXT,
                reason TEXT
            );
            "#,
        )
        .await
        .expect("seed pg e2e schema");
    client
        .execute(
            "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, group_id) VALUES ($1, 'e2e', $2, $3, 'active', 4, 1)",
            &[&"ak_e2e_1", &"sk-e2e-redacted", &key_hash],
        )
        .await
        .expect("seed api_keys");
    client
        .execute(
            "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default) VALUES ('ak_e2e_1', '__virtual_claude__', 1)",
            &[],
        )
        .await
        .expect("seed api_key_pool_bindings");
    client
        .execute(
            "INSERT INTO api_endpoints (id, name, disabled, base_url, protocol, body_policy) VALUES ('ep1', 'Mock Anthropic', 0, $1, 'anthropic', 'caller')",
            &[&upstream_base_url],
        )
        .await
        .expect("seed api_endpoints");
    client
        .execute(
            "INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, disabled) VALUES ('epk1', 'ep1', 'sk-ant-upstream', 0)",
            &[],
        )
        .await
        .expect("seed api_endpoint_keys");
}

#[cfg(unix)]
#[tokio::test]
async fn wired_anthropic_dataplane_e2e_auth_dispatch_quota_logs_and_cache_invalidate() {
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
    let sock_path = data_dir.join("run").join("scheduler.sock");
    let token = "tok_e2e_secret".to_owned();
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Anthropic,
        scheduler_socket: sock_path.clone(),
        scheduler_cap_file: data_dir.join("run").join("scheduler.cap.json"),
        scheduler_token_file: data_dir.join("run").join("scheduler.token"),
        internal_token: token.clone(),
        manage_node: false,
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
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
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
                "SELECT COUNT(*), COALESCE(SUM(total_cost), 0.0::DOUBLE PRECISION), COALESCE(SUM(actual_cost), 0.0::DOUBLE PRECISION), MAX(price_source) FROM usage_logs WHERE request_id = 'req_e2e_native_001'",
                &[],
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
    // Billing flushes can invalidate auth entries and the L1 TTL can expire while
    // the database assertions run. Seed a fresh entry immediately before the UDS call.
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("e2e_setup"));
    wired
        .store
        .auth
        .authenticate_api_key(raw_key)
        .await
        .unwrap()
        .expect("seeded test API key should authenticate");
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
    drop(wired);
    pg.cleanup().await;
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

    // Explicit `VM2API_DB_DRIVER=sqlite` must fail closed with clear v2.0.0 removal error.
    let sqlite_reject = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
        .env("VM2API_DB_DRIVER", "sqlite")
        .env("KIN_RUST_DATAPLANE_MODE", "off")
        .env("KIN_GATEWAY_MANAGE_NODE", "0")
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

    node_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn anthropic_dataplane_enforces_inbound_gates_quota_and_streaming_concurrency() {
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
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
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
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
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
    drop(wired);
    pg.cleanup().await;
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
async fn wave4_usd_quota_sync_flush_pool_whitelist_allowed_models_and_internal_frame_strip() {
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
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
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

// ============================================================================
// Wave 3 Unified Multi-Protocol, Zstd, WS Warmup/Continuation, Fallback & JEV E2E
// ============================================================================

async fn rfc6455_write_masked_text(stream: &mut tokio::net::TcpStream, text: &str) {
    use tokio::io::AsyncWriteExt;
    let payload = text.as_bytes();
    let mask = [0x37u8, 0xFA, 0x21, 0x3D];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x81); // FIN + opcode=1 (Text)
    if payload.len() < 126 {
        frame.push(0x80 | (payload.len() as u8));
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    stream.write_all(&frame).await.expect("write ws text frame");
}

async fn rfc6455_read_server_text(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.expect("read ws hdr");
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7F) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.expect("read ws u16 len");
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.expect("read ws u64 len");
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await.expect("read ws mask");
        }
        let mut payload = vec![0u8; len];
        stream
            .read_exact(&mut payload)
            .await
            .expect("read ws payload");
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        if opcode == 0x9 {
            // Ping -> ignore in test loop
            continue;
        }
        assert_eq!(opcode, 0x1, "expected WS Text frame, got opcode {opcode}");
        return String::from_utf8(payload).expect("valid utf8 ws text");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn wave3_unified_zstd_responses_cross_proto_chat_gemini_count_tokens_and_redaction_e2e() {
    use gateway_bin::DataplanePlatforms;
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
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());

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
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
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

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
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
        assert_eq!(caps[0]["request_id"], "gateway-u1");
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
                assert_ne!(event["type"], "error");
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
    let gem_body = r#"{"systemInstruction":{"parts":[{"text":"You are Claude Code, Anthropic's official CLI.\nAlways write clean Rust."}]},"contents":[{"role":"user","parts":[{"text":"hello gemini"}]}]}"#;
    if cfg.redis_state_url.is_some() {
        use gateway_store::TurnLeaseOp;
        let cache = &wired.store.cache;
        let keys = ["a".repeat(64)];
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
                .header("x-goog-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(gem_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_sse_resp.status(), StatusCode::OK);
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
            .any(|event| event.request_id.as_deref() == Some("gateway-u1"))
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

async fn open_warmed_responses_ws(
    ws_state: GatewayHttpState,
    raw_key: &str,
) -> (tokio::task::JoinHandle<()>, tokio::net::TcpStream, String) {
    use tokio::io::AsyncWriteExt;

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let ws_app = build_gateway_router(ws_state);
    let gw_task = tokio::spawn(async move {
        axum::serve(gw_listener, ws_app).await.unwrap();
    });

    let mut tcp = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
    let upgrade_req = format!(
        "GET /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {raw_key}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    tcp.write_all(upgrade_req.as_bytes()).await.unwrap();
    // TCP can split the upgrade headers across reads. The server waits for our first turn.
    let mut headers = BufReader::new(&mut tcp).lines();
    let status = headers
        .next_line()
        .await
        .unwrap()
        .expect("missing upgrade status");
    assert!(
        status.starts_with("HTTP/1.1 101 "),
        "expected WS upgrade, got: {status}"
    );
    while !headers
        .next_line()
        .await
        .unwrap()
        .expect("incomplete upgrade")
        .is_empty()
    {}

    // Turn 1: `generate: false` warmup frame -> 3 bare JSON events, zero upstream call!
    let warmup_msg = r#"{"type":"response.create","response":{"model":"gpt-5.4","generate":false,"instructions":"Warmup rule 42","input":"Initial warmup context"}}"#;
    rfc6455_write_masked_text(&mut tcp, warmup_msg).await;
    let mut warmup_resp_id = String::new();
    for expected_type in [
        "response.created",
        "response.in_progress",
        "response.completed",
    ] {
        let frame_txt = rfc6455_read_server_text(&mut tcp).await;
        assert!(
            !frame_txt.contains("data:"),
            "WS frame must be bare JSON: {frame_txt}"
        );
        let v: Value = serde_json::from_str(&frame_txt).unwrap();
        assert_eq!(v["type"], expected_type);
        if expected_type == "response.completed" {
            warmup_resp_id = v["response"]["id"].as_str().unwrap().to_owned();
        }
    }
    assert!(warmup_resp_id.starts_with("resp_warmup_"));
    (gw_task, tcp, warmup_resp_id)
}

async fn assert_responses_ws_close_reply(mut tcp: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A client-initiated Close after a complete response must receive an unmasked
    // Close reply, not just transport EOF. Payload: 1000 (normal) and "ok".
    let mask = [0x37, 0xfa, 0x21, 0x3d];
    let payload = [0x03, 0xe8, b'o', b'k'];
    let mut close = vec![0x88, 0x84];
    close.extend_from_slice(&mask);
    close.extend(payload.iter().zip(mask).map(|(byte, key)| byte ^ key));
    tcp.write_all(&close).await.unwrap();
    let mut reply = [0u8; 6];
    tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut reply))
        .await
        .expect("timed out waiting for close reply")
        .expect("transport ended before close reply");
    assert_eq!(reply, [0x88, 0x04, 0x03, 0xe8, b'o', b'k']);
}

// #4069: the regular Rust CI job has no PostgreSQL service. Exercise the actual
// Responses session and its queued Close reply even when the full E2E below skips.
#[tokio::test]
async fn responses_ws_echoes_close_after_warmup_without_postgres() {
    use gateway_store::{AuthStoreConfig, GatewayAuthStore};

    let tmp = TempDir::new("ws-close");
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.join("data"),
        routing_file: tmp.path.join("routing.json"),
        // The runtime needs a pool config, but local auth and warmup need no database.
        database_url: Some("postgresql://test@127.0.0.1:1/test?sslmode=disable".to_owned()),
        pg_connect_timeout_ms: 500,
        manage_node: false,
        ..Default::default()
    };
    fs::create_dir_all(&cfg.data_dir).unwrap();
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired = WiredGatewayRuntime::open(&cfg, engine).await.unwrap();
    wired.stop_background_jobs();
    let raw_key = uuid::Uuid::new_v4().to_string();
    let mut dp = wired.dataplane.clone();
    dp.auth_store = GatewayAuthStore::new(
        wired.store.db.clone(),
        Arc::clone(&wired.store.cache),
        AuthStoreConfig {
            master_api_key: Some(raw_key.clone()),
            ..Default::default()
        },
    );
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(dp),
    );
    let (gw_task, tcp, _) = tokio::time::timeout(
        Duration::from_secs(5),
        open_warmed_responses_ws(state, &raw_key),
    )
    .await
    .expect("timed out waiting for Responses warmup");
    assert_responses_ws_close_reply(tcp).await;
    gw_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn wave3_websocket_responses_warmup_continuation_platform_fallback_and_live_jev_e2e() {
    use gateway_bin::DataplanePlatforms;

    let Some(pg) = TestPg::open("wave3_ws_jev").await else {
        return;
    };
    let tmp = TempDir::new("wave3-ws-jev");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false}"#,
    )
    .unwrap();

    // 1. Mock the live vm2-review JEV client at `/v1/systemone`.
    let jev_calls = Arc::new(AtomicUsize::new(0));
    let jev_calls_srv = Arc::clone(&jev_calls);
    let mock_jev = Router::new().route(
        "/v1/systemone",
        post(move |Json(body): Json<Value>| {
            let calls = Arc::clone(&jev_calls_srv);
            async move {
                assert_eq!(body["questions"]["nsfw"]["type"], "noul");
                let state = body["state"].as_str().unwrap();
                calls.fetch_add(1, Ordering::SeqCst);
                let nsfw_score = if state.contains("FORBIDDEN_JEV_TRIGGER") {
                    0.01
                } else {
                    0.99
                };
                Json(json!({"answers": {"nsfw": {"noul": nsfw_score}}}))
            }
        }),
    );
    let jev_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jev_addr = jev_listener.local_addr().unwrap();
    let jev_task = tokio::spawn(async move {
        let _ = axum::serve(jev_listener, mock_jev).await;
    });

    // 2. Mock UDS `kin-codex-kernel` capturing Turn 2 expanded history
    let codex_sock = run_dir.join("codex-kernel.sock");
    let codex_turn_bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let codex_bodies_srv = Arc::clone(&codex_turn_bodies);
    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();
    let codex_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/codex/responses",
            post(move |body: Bytes| {
                let cap = Arc::clone(&codex_bodies_srv);
                async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    cap.lock().unwrap().push(v);
                    let sse = concat!(
                        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ws_t2\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n",
                        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"WS Turn 2 OK\"}\n\n",
                        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ws_t2\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"WS Turn 2 OK\"}]}],\"usage\":{\"input_tokens\":18,\"output_tokens\":4}}}\n\n",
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

    // 3. Mock hosted Node `:8788` verifying smooth fallback when a platform is disabled
    let node_fallback_hits = Arc::new(AtomicUsize::new(0));
    let nf_hits_srv = Arc::clone(&node_fallback_hits);
    let mock_node = Router::new().fallback(move |req: Request<Body>| {
        let hits = Arc::clone(&nf_hits_srv);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            Json(json!({
                "fallback": "hosted_node",
                "path": req.uri().path(),
            }))
        }
    });
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = node_listener.local_addr().unwrap();
    let node_task = tokio::spawn(async move {
        let _ = axum::serve(node_listener, mock_node).await;
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());

    let raw_key = "sk-wave3-ws-key";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_key, "http://127.0.0.1:1").await;
    // The temporary project has only the fallback `safety` question. Pin the question
    // the mock scores so a missing answer cannot turn into a fail-open pass.
    let jev_cfg_str = json!({
        "enabled": true,
        "openai_platform_enabled": true,
        "questions": [{"id": "nsfw", "instructions": "Is this content safe for work?"}],
        "fail_open": false,
        "base_url": format!("http://{jev_addr}"),
        "api_key": "jev-secret-k1",
        "safety_threshold": 0.5,
        "block_if_below": true
    })
    .to_string();
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "DELETE FROM api_key_pool_bindings WHERE api_key_id = 'ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&jev_cfg_str],
            )
            .await
            .unwrap();
    }
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into(), "risk:".into()], Some("test"));
    wired.store.risk.refresh_all().await.unwrap();

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-ws"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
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
            }],
            pools: vec![PoolConfig {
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
            }],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    // A) Real TCP WebSocket `GET /v1/responses`: Turn 1 warmup (`generate: false`) -> Turn 2 continuation!
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let ws_state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        node_addr.to_string(),
        Some(wired.dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
    let (gw_task, mut tcp, warmup_resp_id) =
        open_warmed_responses_ws(ws_state.clone(), raw_key).await;
    assert_eq!(
        codex_turn_bodies.lock().unwrap().len(),
        0,
        "warmup turn must not hit upstream codex kernel"
    );

    // Turn 2: `previous_response_id` continuation -> expands warmup state & streams bare JSON frames!
    let turn2_msg = json!({
        "type": "response.create",
        "response": {
            "model": "gpt-5.4",
            "previous_response_id": warmup_resp_id,
            "input": "Execute step two"
        }
    })
    .to_string();
    rfc6455_write_masked_text(&mut tcp, &turn2_msg).await;

    let mut saw_delta = false;
    let mut saw_completed = false;
    while !saw_completed {
        let frame_txt = rfc6455_read_server_text(&mut tcp).await;
        assert!(!frame_txt.contains("[DONE]"));
        let v: Value = serde_json::from_str(&frame_txt).unwrap();
        if v["type"] == "response.output_text.delta" && v["delta"] == "WS Turn 2 OK" {
            saw_delta = true;
        }
        if v["type"] == "response.completed" {
            saw_completed = true;
        }
    }
    assert!(saw_delta && saw_completed);
    {
        let bodies = codex_turn_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        let sent_str = bodies[0].to_string();
        assert!(
            sent_str.contains("Warmup rule 42")
                && sent_str.contains("Initial warmup context")
                && sent_str.contains("Execute step two"),
            "Turn 2 must carry expanded warmup instructions + items: {sent_str}"
        );
    }

    assert_responses_ws_close_reply(tcp).await;

    // B) Each independent POST must reach JEV. Only the safe one reaches Codex.
    let all_app = build_gateway_router(ws_state);
    let post_response = |input: &str| {
        let body = json!({"model": "gpt-5.4", "stream": false, "input": input});
        Request::builder()
            .method(Method::POST)
            .uri("/v1/responses")
            .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let calls_after_ws = jev_calls.load(Ordering::SeqCst);
    let allowed = all_app
        .clone()
        .oneshot(post_response("Summarize the meeting notes"))
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(jev_calls.load(Ordering::SeqCst), calls_after_ws + 1);
    assert_eq!(codex_turn_bodies.lock().unwrap().len(), 2);

    let blocked = all_app
        .oneshot(post_response("Trigger FORBIDDEN_JEV_TRIGGER check"))
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let error: Value =
        serde_json::from_slice(&blocked.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(error["error"]["code"], "policy_blocked");
    assert_eq!(jev_calls.load(Ordering::SeqCst), calls_after_ws + 2);
    assert_eq!(
        codex_turn_bodies.lock().unwrap().len(),
        2,
        "JEV-blocked request must never reach upstream slot"
    );

    // C) Smooth per-platform fallback (`KIN_RUST_DATAPLANE_PLATFORMS=anthropic`) proxies Codex & Gemini to Node!
    let anthropic_only = DataplanePlatforms::parse_env(Some("anthropic"), DataplaneMode::Off);
    let partial_state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Anthropic,
        node_addr.to_string(),
        Some(wired.dataplane.clone()),
    )
    .with_dataplane_platforms(anthropic_only);
    let partial_app = build_gateway_router(partial_state);

    for (uri, payload) in [
        ("/v1/responses", r#"{"model":"gpt-5.4","input":"hi"}"#),
        (
            "/v1beta/models/gemini-2.5-pro:generateContent",
            r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
        ),
    ] {
        let fb_resp = partial_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fb_resp.status(), StatusCode::OK);
        let fb_json: Value =
            serde_json::from_slice(&fb_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(fb_json["fallback"], "hosted_node");
    }
    assert_eq!(node_fallback_hits.load(Ordering::SeqCst), 2);

    wired.stop_background_jobs();
    gw_task.abort();
    codex_task.abort();
    jev_task.abort();
    node_task.abort();
    drop(wired);
    pg.cleanup().await;
}

#[tokio::test]
async fn mode_all_parity_master_panel_auth_rate_limit_count_tokens_refusal_and_raw_sse_e2e() {
    use gateway_bin::{DataplanePlatforms, GatewayRateLimiter};
    use gateway_store::{AuthStoreConfig, GatewayAuthStore, sha256_hex};

    let Some(pg) = TestPg::open("mode_all_par").await else {
        return;
    };
    let tmp = TempDir::new("mode-all-parity");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    // Explicit `compatibility.count_tokens: false` -> MUST return 404, `claude_code_only: true` ON!
    fs::write(
        config_dir.join("routing.json"),
        r#"{"compatibility":{"claude_code_only":true,"count_tokens":false}}"#,
    )
    .unwrap();

    let panel_admin_tok = "kin-panel-e2e-admin-tok";
    let panel_sessions_path = data_dir.join("panel-sessions.json");
    let exp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 3_600_000;
    fs::write(
        &panel_sessions_path,
        serde_json::to_string(&json!({
            sha256_hex(panel_admin_tok.as_bytes()): {
                "user": "admin_e2e",
                "role": "admin",
                "exp": exp_ms
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_hits_srv = Arc::clone(&upstream_hits);
    let mock_anthropic = Router::new().route(
        "/v1/messages",
        post(move |body: Bytes| {
            let hits = Arc::clone(&upstream_hits_srv);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let text = String::from_utf8_lossy(&body);
                if text.contains("TRIGGER_POLICY_REFUSAL") {
                    return (
                        StatusCode::BAD_REQUEST,
                        [(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        )],
                        Body::from(
                            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Output blocked by content filtering policy (Usage Policy)"}}"#,
                        ),
                    );
                }
                // Include a raw SSE comment + exact frame payload to verify RawSseFastPath passthrough!
                let sse = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_raw_fp_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":15,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"RawSSE fast path ok\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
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
            }
        }),
    );
    let ant_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ant_addr = ant_listener.local_addr().unwrap();
    let ant_task = tokio::spawn(async move {
        let _ = axum::serve(ant_listener, mock_anthropic).await;
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());

    let raw_managed_key = "sk-managed-parity-key";
    let raw_master_key = "sk-master-parity-key";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_managed_key, &format!("http://{ant_addr}")).await;
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO users (id, email, username, role, status) VALUES ('usr_admin_e2e', 'admin_e2e@example.test', 'admin_e2e', 'admin', 'active')",
                &[],
            )
            .await
            .unwrap();
    }
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open parity runtime");
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    // Inject explicit Master Key + panel sessions file into auth_store for deterministic test isolation.
    let explicit_auth = GatewayAuthStore::new(
        wired.store.db.clone(),
        Arc::clone(&wired.store.cache),
        AuthStoreConfig {
            master_api_key: Some(raw_master_key.to_owned()),
            panel_sessions_file: Some(panel_sessions_path),
            ..AuthStoreConfig::default()
        },
    );
    let mut dp = wired.dataplane.clone();
    dp.auth_store = explicit_auth;

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-parity"),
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
                    max_concurrency: 10,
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
                    id: CompactString::const_new("pool-e2e"),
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
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    // Explicit rate cap = 2, slow refill -> caps Panel & explicit Master Key, while managed key follows panel limits.
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(dp),
    )
    .with_dataplane_platforms(DataplanePlatforms::all())
    .with_rate_limiter(GatewayRateLimiter::new(2.0, 0.001, true));
    let app = build_gateway_router(state);

    // 1) `/v1/messages/count_tokens` MUST return 404 when `routing.compatibility.count_tokens` is `false`!
    let ct_off = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages/count_tokens")
                .header("x-api-key", raw_managed_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        ct_off.status(),
        StatusCode::NOT_FOUND,
        "count_tokens must return 404 when explicitly disabled"
    );

    // 2) Master Key + `x-kin-pin-vm` bypasses `claude_code_only` and streams via RawSseFastPath (eligible)!
    for i in 0..2 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/messages")
                    .header("x-api-key", raw_master_key)
                    .header("x-kin-pin-vm", "ep1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"model":"claude-sonnet-4-6","max_tokens":64,"stream":true,"messages":[{{"role":"user","content":"master diag {i}"}}]}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes())
            .into_owned();
        assert!(body.contains("RawSSE fast path ok"), "got: {body}");
    }

    // 3rd Master Key request hits explicit `KIN_RATE_CAP=2` -> HTTP 429 `gateway_rate_limit` + `Retry-After`!
    let master_limited = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_master_key)
                .header("x-kin-pin-vm", "ep1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"over cap"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(master_limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(master_limited.headers().contains_key(header::RETRY_AFTER));
    let lim_body = String::from_utf8_lossy(
        &master_limited
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .into_owned();
    assert!(lim_body.contains("gateway_rate_limit"), "got: {lim_body}");

    // 3) Panel session token via `Cookie: kin_panel_token=...` authenticates, bypasses `claude_code_only`
    //    with `x-kin-pin-vm`, and hits 429 `gateway_rate_limit` after 2 requests!
    for i in 0..2 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/messages")
                    .header(header::COOKIE, format!("foo=bar; kin_panel_token={panel_admin_tok}"))
                    .header("x-kin-pin-vm", "ep1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"model":"claude-sonnet-4-6","max_tokens":64,"stream":true,"messages":[{{"role":"user","content":"panel diag {i}"}}]}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let panel_limited = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-panel-token", panel_admin_tok)
                .header("x-kin-pin-vm", "ep1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"panel over cap"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(panel_limited.status(), StatusCode::TOO_MANY_REQUESTS);

    // 4) Non-official managed key is rejected (403 claude_code_only); then after switching
    //    `claude_code_only: false` + `count_tokens: false`, upstream HTTP 400 Policy Refusal
    //    writes back to Risk DB so Turn 2 on the same session is immediately blocked pre-dispatch
    //    with ZERO additional upstream hits!
    let unverified_managed = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_managed_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":false,"messages":[{"role":"user","content":"spoofed"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unverified_managed.status(), StatusCode::FORBIDDEN);

    tokio::time::sleep(Duration::from_millis(25)).await;
    fs::write(
        config_dir.join("routing.json"),
        r#"{"compatibility":{"claude_code_only":false,"count_tokens":false}}"#,
    )
    .unwrap();
    wired.store.runtime_view.refresh_files_now();

    let build_refusal_req = |msg: &str| {
        Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("x-api-key", raw_managed_key)
            .header("x-session-id", "sess_e2e_refusal_writeback")
            .header("x-device-id", "dev_e2e_refusal_writeback")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"model":"claude-sonnet-4-6","max_tokens":64,"stream":false,"messages":[{{"role":"user","content":"{msg}"}}]}}"#
            )))
            .unwrap()
    };

    let hits_before_refusal = upstream_hits.load(Ordering::SeqCst);
    let refusal_turn1 = app
        .clone()
        .oneshot(build_refusal_req("TRIGGER_POLICY_REFUSAL"))
        .await
        .unwrap();
    assert_eq!(refusal_turn1.status(), StatusCode::BAD_REQUEST);
    let hits_after_turn1 = upstream_hits.load(Ordering::SeqCst);
    assert_eq!(hits_after_turn1, hits_before_refusal + 1);

    let refusal_turn2 = app
        .clone()
        .oneshot(build_refusal_req("normal follow-up should be blocked"))
        .await
        .unwrap();
    assert_eq!(refusal_turn2.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        hits_after_turn1,
        "Turn 2 on refused session/device must be blocked pre-dispatch with 0 upstream calls"
    );

    wired.stop_background_jobs();
    ant_task.abort();
    drop(wired);
    pg.cleanup().await;
}

/// Closure 1.2 E2E: `cluster_node_direct_links` DB load + hot cache-invalidation refresh into
/// the shared `ClusterDirectDialer` wired across `CragUdsClient`, `CodexUdsClient`,
/// `CragGeminiClient`, and `AgentSessionClient`.
#[cfg(unix)]
#[tokio::test]
async fn closure_1_2_direct_link_db_hydration_and_cache_invalidation_e2e() {
    use gateway_bin::refresh_cluster_direct_links_from_db;

    let Some(pg) = TestPg::open("closure_1_2").await else {
        return;
    };
    let tmp = TempDir::new("closure-1-2");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("routing.json"), "{}").unwrap();

    let tok_v1 = "0123456789abcdef0123456789abcdef_v1_token";
    let tok_v2 = "fedcba9876543210fedcba9876543210_v2_token";
    let pin_v1 = "a".repeat(64);
    let pin_v2 = "b".repeat(64);

    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS cluster_node_direct_links (
                    node_id TEXT PRIMARY KEY,
                    address TEXT NOT NULL,
                    port INTEGER NOT NULL DEFAULT 7790,
                    token TEXT NOT NULL,
                    cert_sha256 TEXT
                );",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO cluster_node_direct_links (node_id, address, port, token, cert_sha256)
                 VALUES ('node-eu-1', '127.0.0.1', 17790, $1, $2)",
                &[&tok_v1, &pin_v1],
            )
            .await
            .unwrap();
    }

    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        ..Default::default()
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");

    let loaded =
        refresh_cluster_direct_links_from_db(&wired.store.scheduler_store, &wired.direct_dialer)
            .await;
    assert_eq!(loaded, 1);

    // Shared Arc across WiredGatewayRuntime, GatewayDataPlane, and AgentSessionClient
    let link = wired
        .dataplane
        .direct_dialer
        .get_link("node-eu-1")
        .expect("loaded direct link");
    assert_eq!(link.address, "127.0.0.1");
    assert_eq!(link.port, 17790);
    assert_eq!(link.token, tok_v1);
    assert_eq!(link.cert_sha256, pin_v1);
    assert!(
        wired
            .dataplane
            .agent_sessions
            .direct_dialer()
            .and_then(|d| d.get_link("node-eu-1"))
            .is_some(),
        "AgentSessionClient must share the wired ClusterDirectDialer"
    );

    // Update DB row & trigger cache invalidation -> metadata_telemetry_syncer hot-reloads it!
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "UPDATE cluster_node_direct_links SET port = 17791, token = $1, cert_sha256 = $2 WHERE node_id = 'node-eu-1'",
                &[&tok_v2, &pin_v2],
            )
            .await
            .unwrap();
    }

    wired.store.cache.invalidate_prefixes(
        &["cluster_node_direct_links".to_owned()],
        Some("e2e_direct_link_update"),
    );

    let mut refreshed = false;
    for _ in 0..40 {
        if let Some(updated) = wired.direct_dialer.get_link("node-eu-1") {
            if updated.port == 17791 && updated.token == tok_v2 && updated.cert_sha256 == pin_v2 {
                refreshed = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        refreshed,
        "cache invalidation must wake metadata_telemetry_syncer and hot-reload cluster_node_direct_links"
    );

    wired.stop_background_jobs();
    drop(wired);
    pg.cleanup().await;
}

/// Closure 1.3 E2E: Full 3-layer `PriceCatalog` (`override > models.dev > builtin`) wired into
/// real HTTP `/v1/messages` + `/v1/responses` + `gemini-4-carbon` 3x OAuth billing and DB persistence.
#[cfg(unix)]
#[tokio::test]
async fn closure_1_3_three_layer_pricing_override_and_multiplatform_e2e() {
    use gateway_bin::{DataplanePlatforms, refresh_price_catalog_from_db};
    use gateway_upstream::{PricingChannelContext, UnifiedPricingInput};

    let Some(pg) = TestPg::open("closure_1_3").await else {
        return;
    };
    let tmp = TempDir::new("closure-1-3");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false}"#,
    )
    .unwrap();

    // Mock Anthropic non-stream upstream returning tokens + web_search + advisor iterations
    let mock_upstream = Router::new().route(
        "/v1/messages",
        post(|| async move {
            Json(json!({
                "id": "msg_price_e2e",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{"type": "text", "text": "priced ok"}],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 100000,
                    "output_tokens": 50000,
                    "server_tool_use": { "web_search_requests": 2 }
                }
            }))
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_task = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let raw_key = "sk-e2e-price-1-3";
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        ..Default::default()
    };

    seed_e2e_pg(&pg.pool, raw_key, &format!("http://{up_addr}")).await;

    // Seed DB custom price override (`input: $10/M, output: $40/M`) for `claude-sonnet-4-6`!
    // For 100k in + 50k out + 2 web_search ($0.01 each):
    // input_cost = 1.0, output_cost = 2.0, web_search_cost = 0.02 -> total_cost = 3.02!
    {
        let client = pg.pool.get().await.unwrap();
        let override_json =
            r#"{"anthropic/claude-sonnet-4-6":{"input":10.0,"output":40.0,"cache_read":1.0}}"#;
        client
            .execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ('model_price_overrides', $1, '2026-12-07T00:00:00Z')",
                &[&override_json],
            )
            .await
            .unwrap();
    }

    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");

    assert!(
        refresh_price_catalog_from_db(&wired.store.scheduler_store, &wired.price_catalog).await
    );
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();

    // Verify 3-layer catalog also prices OpenAI `gpt-5.4` & Gemini `gemini-4-carbon` 3x OAuth
    let oai_cost = wired.price_catalog.calculate_cost(
        "gpt-5.4",
        &UnifiedPricingInput {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        },
        1.0,
        0,
    );
    assert!(oai_cost.known && oai_cost.total_cost > 0.0);

    let gem_oauth = wired.price_catalog.calculate_cost(
        "gemini-4-carbon",
        &UnifiedPricingInput {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            channel: PricingChannelContext {
                via: Some("craggemini".to_owned()),
                auth_method: Some("oauth".to_owned()),
            },
            ..Default::default()
        },
        1.0,
        0,
    );
    let gem_apikey = wired.price_catalog.calculate_cost(
        "gemini-4-carbon",
        &UnifiedPricingInput {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            channel: PricingChannelContext {
                via: Some("api-direct".to_owned()),
                auth_method: Some("apikey".to_owned()),
            },
            ..Default::default()
        },
        1.0,
        0,
    );
    assert!(gem_oauth.known && gem_apikey.known);
    assert!(
        (gem_oauth.total_cost - gem_apikey.total_cost * 3.0).abs() < 1e-4,
        "gemini-4-carbon OAuth must be 3x apikey ({} vs {})",
        gem_oauth.total_cost,
        gem_apikey.total_cost
    );

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-price"),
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
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
    let app = build_gateway_router(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header("x-request-id", "req_price_override_1")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":false,"messages":[{"role":"user","content":"price check"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    wired
        .store
        .logs
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    wired
        .store
        .auth
        .drain_billing_with_timeout(Duration::from_secs(3))
        .await
        .unwrap();

    let (input_cost, output_cost, ws_cost, total_cost, price_source): (f64, f64, f64, f64, String) = {
        let client = pg.pool.get().await.unwrap();
        let r = client
            .query_one(
                "SELECT input_cost, output_cost, web_search_cost, total_cost, price_source
                 FROM usage_logs WHERE request_id = 'req_price_override_1'",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4))
    };
    assert_eq!(price_source, "override");
    assert!((input_cost - 1.0).abs() < 1e-6, "input_cost={input_cost}");
    assert!(
        (output_cost - 2.0).abs() < 1e-6,
        "output_cost={output_cost}"
    );
    assert!((ws_cost - 0.02).abs() < 1e-6, "ws_cost={ws_cost}");
    assert!((total_cost - 3.02).abs() < 1e-6, "total_cost={total_cost}");

    let quota_used: f64 = {
        let client = pg.pool.get().await.unwrap();
        client
            .query_one("SELECT quota_used FROM api_keys WHERE id = 'ak_e2e_1'", &[])
            .await
            .unwrap()
            .get(0)
    };
    assert!((quota_used - 3.02).abs() < 1e-5, "quota_used={quota_used}");

    wired.stop_background_jobs();
    up_task.abort();
    drop(wired);
    pg.cleanup().await;
}

/// Closure 1.4 E2E: Sticky bindings & penalties durably persisted on SIGTERM/background flush into
/// PostgreSQL `scheduler_sticky_bindings`, ACKed cleanly, and automatically hydrated on restart by a
/// fresh `SchedulerEngine` + `WiredGatewayRuntime::open` without Node push.
#[cfg(unix)]
#[tokio::test]
async fn closure_1_4_sticky_persistence_handover_and_cold_restart_hydration_e2e() {
    use scheduler_proto::{
        AcquireRequest, ApiKeyScope, CommitRequest, ModelFamily, PoolBindingMode, ReleaseOutcome,
        ReleaseRequest, StickyQuery,
    };

    let Some(pg) = TestPg::open("closure_1_4").await else {
        return;
    };
    let tmp = TempDir::new("closure-1-4");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("routing.json"), "{}").unwrap();

    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS settings (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL,
                    updated_at TEXT
                );
                CREATE TABLE IF NOT EXISTS scheduler_sticky_bindings (
                    scope_kind TEXT NOT NULL,
                    pool_id TEXT NOT NULL,
                    model_family TEXT NOT NULL,
                    identity_id TEXT NOT NULL,
                    node_type TEXT NOT NULL,
                    node_id TEXT NOT NULL,
                    machine_id TEXT,
                    stood_in INTEGER NOT NULL DEFAULT 0,
                    bound_at_ms BIGINT NOT NULL,
                    last_seen_ms BIGINT NOT NULL,
                    expires_at_ms BIGINT NOT NULL,
                    hits BIGINT NOT NULL DEFAULT 1,
                    generation BIGINT NOT NULL DEFAULT 1,
                    PRIMARY KEY (scope_kind, pool_id, model_family, identity_id)
                );
                CREATE TABLE IF NOT EXISTS scheduler_node_penalties (
                    node_type TEXT NOT NULL,
                    node_id TEXT NOT NULL,
                    model_scope TEXT NOT NULL,
                    reason TEXT NOT NULL,
                    cooldown_until_ms BIGINT NOT NULL,
                    ladder_step INTEGER NOT NULL DEFAULT 0,
                    updated_at TEXT,
                    PRIMARY KEY (node_type, node_id, model_scope)
                );",
            )
            .await
            .unwrap();
    }

    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        ..Default::default()
    };

    // Instance 1: boot, create sticky binding, persist via `finalize_sigterm_with_persistence`
    let engine1 = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired1 = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine1))
        .await
        .expect("open wired runtime 1");

    engine1.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-persist-1"),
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

    // Stop bg flusher before acquire so we prove `finalize_sigterm_with_persistence` persists it!
    wired1
        .stop_background_jobs_graceful(Duration::from_secs(2))
        .await;

    let acq = engine1
        .acquire(AcquireRequest {
            request_id: CompactString::const_new("req_sticky_persist_1"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep-persist-1"),
            min_config_version: 1,
            origin_pool_id: CompactString::const_new("__virtual_claude__"),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                pool_binding_mode: PoolBindingMode::LegacyScope,
                ..ApiKeyScope::default()
            },
            model: CompactString::const_new("claude-sonnet-4-6"),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic.messages"),
            machine_id: None,
            session_id: CompactString::const_new("sess_durable_42"),
            legacy_session_id: None,
            session_id_source: None,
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
        })
        .await
        .expect("acquire sticky lease");
    let commit = engine1.commit(CommitRequest {
        lease_id: acq.lease_id.clone(),
    });
    assert!(commit.committed);
    engine1.release(ReleaseRequest {
        lease_id: acq.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: Some(200),
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: Some(12),
        tokens_used: Some(100),
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert!(
        engine1.health().dirty_deltas >= 1,
        "committed sticky binding must produce a dirty delta before SIGTERM"
    );

    let handover = HandoverCoordinator::new(GatewayRole::Leader, None);
    handover
        .finalize_sigterm_with_persistence(
            None,
            Some(&wired1.dataplane.log_sink),
            Some(&wired1.store.auth),
            Some(&engine1),
            Some(&wired1.store.scheduler_store),
            Some(&wired1.store.observability),
        )
        .await;
    assert_eq!(
        engine1.health().dirty_deltas,
        0,
        "SIGTERM handover must durably persist and ACK all DirtyDeltaRing entries"
    );

    let persisted_count: i64 = {
        let client = pg.pool.get().await.unwrap();
        client
            .query_one(
                "SELECT COUNT(*) FROM scheduler_sticky_bindings
                 WHERE identity_id = 'sess_durable_42' AND node_id = 'ep1'",
                &[],
            )
            .await
            .unwrap()
            .get(0)
    };
    assert_eq!(persisted_count, 1);

    // Instance 2 (cold restart): opens SAME PostgreSQL schema -> auto-hydrates sticky binding at startup!
    let engine2 = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired2 = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine2))
        .await
        .expect("open wired runtime 2");
    let hydrated = engine2.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("sess_durable_42")),
        ..Default::default()
    });
    assert_eq!(
        hydrated.bindings.len(),
        1,
        "cold-restarted SchedulerEngine must auto-hydrate persisted sticky binding from DB"
    );
    assert_eq!(hydrated.bindings[0].node_key.as_str(), "api_endpoint:ep1");
    assert_eq!(
        engine2.health().dirty_deltas,
        0,
        "startup hydration must not re-mark DirtyDeltaRing dirty"
    );

    wired2.stop_background_jobs();
    drop(wired2);
    drop(wired1);
    pg.cleanup().await;
}

/// Closure 1.5 E2E: `POST /v1/agent/sessions` routed natively in Rust `proxy.rs`, remapping
/// `session_id` back to `public_session_id`, billing terminal `result` usage into PostgreSQL,
/// firing `/internal/v1/cancel` on client disconnect, and falling back to Node in `DataplaneMode::Off`.
#[cfg(unix)]
#[tokio::test]
async fn closure_1_5_agent_sessions_streaming_billing_cancel_and_fallback_e2e() {
    use gateway_bin::DataplanePlatforms;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier};
    use gateway_store::VmRuntimeRecord;
    use gateway_upstream::{AgentSessionClient, CragUdsClient};
    use tokio::net::UnixListener;

    let Some(pg) = TestPg::open("closure_1_5").await else {
        return;
    };

    struct AllowTestLicense;
    impl CragLicenseVerifier for AllowTestLicense {
        fn check_slot(
            &self,
            _project_root: &std::path::Path,
            _vm: &VmRuntimeRecord,
            _now_unix_sec: i64,
        ) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("closure-1-5");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    let vms_dir = tmp.path.join("vms");
    let slot_dir = vms_dir.join("vm-agent-1");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&slot_dir).unwrap();
    fs::write(config_dir.join("routing.json"), "{}").unwrap();
    fs::write(slot_dir.join("worker-token"), "tok_agent_slot_secret").unwrap();

    let sock_path = slot_dir.join("crag.sock");
    let cancel_hits = Arc::new(AtomicUsize::new(0));
    let cancel_hits_srv = Arc::clone(&cancel_hits);

    // Mock CRAG v2 UDS kernel serving `/internal/v1/agent/sessions` and `/internal/v1/cancel`
    let uds_listener = UnixListener::bind(&sock_path).unwrap();
    let uds_task = tokio::spawn(async move {
        let app = Router::new()
            .route(
                "/internal/v1/agent/sessions",
                post(|Json(body): Json<Value>| async move {
                    let kernel_sid = body["session_id"]
                        .as_str()
                        .unwrap_or("ks_unknown")
                        .to_owned();
                    let slow = body["prompt"].as_str() == Some("slow_disconnect");
                    if slow {
                        let slow_stream = stream::unfold(kernel_sid, |sid| async move {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            let line = format!(
                                "{}\n",
                                json!({"type":"assistant","session_id":sid,"delta":"tick"})
                            );
                            Some((Ok::<Bytes, Infallible>(Bytes::from(line)), sid))
                        });
                        return axum::response::Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
                            .body(Body::from_stream(slow_stream))
                            .unwrap();
                    }
                    let line1 = format!(
                        "{}\n",
                        json!({
                            "type": "system",
                            "subtype": "init",
                            "session_id": kernel_sid,
                        })
                    );
                    let line2 = format!(
                        "{}\n",
                        json!({
                            "type": "result",
                            "subtype": "success",
                            "session_id": kernel_sid,
                            "model": "claude-sonnet-4-6",
                            "usage": {
                                "input_tokens": 5000,
                                "output_tokens": 1200,
                                "cache_read_input_tokens": 0,
                                "cache_creation_input_tokens": 0
                            },
                            "total_cost_usd": 0.1234
                        })
                    );
                    let body_stream = stream::iter(vec![
                        Ok::<Bytes, Infallible>(Bytes::from(line1)),
                        Ok::<Bytes, Infallible>(Bytes::from(line2)),
                    ]);
                    axum::response::Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
                        .body(Body::from_stream(body_stream))
                        .unwrap()
                }),
            )
            .route(
                "/internal/v1/cancel",
                post(move || {
                    let hits = Arc::clone(&cancel_hits_srv);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "ok": true }))
                    }
                }),
            );
        loop {
            let Ok((stream, _)) = uds_listener.accept().await else {
                break;
            };
            let svc = app.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        io,
                        hyper::service::service_fn(move |req| {
                            let mut s = svc.clone();
                            async move { tower::Service::call(&mut s, req).await }
                        }),
                    )
                    .await;
            });
        }
    });

    // Write VM metadata so RuntimeViewStore discovers `claude_vm:vm-agent-1`
    fs::write(
        vms_dir.join("vm-agent-1.json"),
        json!({
            "id": "vm-agent-1",
            "status": "running",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
            "kernel_socket": sock_path.to_string_lossy(),
            "worker_token_file": slot_dir.join("worker-token").to_string_lossy(),
            "account_id": "acc_agent_1",
            "proxy_ready": true,
            "schedulable": true
        })
        .to_string(),
    )
    .unwrap();

    // Mock Node fallback server for `DataplaneMode::Off` check
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = node_listener.local_addr().unwrap();
    let node_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/agent/sessions",
            post(|| async move { Json(json!({ "fallback": "node_agent_sessions" })) }),
        );
        let _ = axum::serve(node_listener, app).await;
    });

    let raw_key = "sk-e2e-agent-1-5";
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        // The test hand-feeds the topology via `engine.bootstrap` below (legacy Node owner path).
        topology_owner: gateway_bin::TopologyOwner::Node,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_key, "http://127.0.0.1:1").await;
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .expect("open wired runtime");

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-agent"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-agent-1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-agent-1"),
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm-agent-1"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-agent-1"),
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

    // Inject test-allow license verifier onto AgentSessionClient while keeping full WiredGatewayRuntime!
    let mut dp = wired.dataplane.clone();
    let test_crag = Arc::new(
        CragUdsClient::new(
            tmp.path.clone(),
            wired.store.runtime_view.clone(),
            Arc::new(AllowTestLicense),
        )
        .with_direct_dialer(Arc::clone(&wired.direct_dialer)),
    );
    dp.agent_sessions = Arc::new(
        AgentSessionClient::new(test_crag).with_direct_dialer(Arc::clone(&wired.direct_dialer)),
    );

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Anthropic,
        node_addr.to_string(),
        Some(dp.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
    let app = build_gateway_router(state);

    // 1. Streaming happy path + session_id rewrite + billing
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/agent/sessions")
                .header("x-api-key", raw_key)
                .header("x-request-id", "req_agent_e2e_1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"session_id":"pub-sess-99","model":"claude-sonnet-4-6","prompt":"hello agent","stream":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-claude-code-session-id")
            .and_then(|v| v.to_str().ok()),
        Some("pub-sess-99")
    );
    let ndjson = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        ndjson.contains(r#""session_id":"pub-sess-99""#),
        "NDJSON frames must rewrite kernel_session_id back to public_session_id: {ndjson}"
    );
    assert!(
        !ndjson.contains("ks_"),
        "kernel_session_id must never leak to client: {ndjson}"
    );

    wired
        .store
        .logs
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    wired
        .store
        .auth
        .drain_billing_with_timeout(Duration::from_secs(3))
        .await
        .unwrap();

    let (proto_col, via_col, in_tok, out_tok, total_cost): (String, String, i64, i64, f64) = {
        let client = pg.pool.get().await.unwrap();
        let r = client
            .query_one(
                "SELECT protocol, via, input_tokens, output_tokens, total_cost
                 FROM usage_logs WHERE request_id = 'req_agent_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4))
    };
    assert_eq!(proto_col, "anthropic.agent_sessions");
    assert_eq!(via_col, "crag-agent-sessions");
    assert_eq!(in_tok, 5000);
    assert_eq!(out_tok, 1200);
    assert!((total_cost - 0.1234).abs() < 1e-6);

    // 2. Client disconnect mid-stream triggers `/internal/v1/cancel` and releases lease!
    let slow_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/agent/sessions")
                .header("x-api-key", raw_key)
                .header("x-request-id", "req_agent_cancel_1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"session_id":"pub-sess-cancel","prompt":"slow_disconnect","stream":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(slow_resp.status(), StatusCode::OK);
    // Drop response body immediately -> drops `rx` -> triggers `/internal/v1/cancel` + `LeaseGuard` drop!
    drop(slow_resp);
    for _ in 0..40 {
        if cancel_hits.load(Ordering::SeqCst) >= 1 && engine.health().active_leases == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        cancel_hits.load(Ordering::SeqCst) >= 1,
        "client disconnect must fire POST /internal/v1/cancel"
    );
    assert_eq!(engine.health().active_leases, 0);

    // 3. `DataplaneMode::Off` falls back cleanly to hosted Node
    let off_state = GatewayHttpState::new(
        handover,
        DataplaneMode::Off,
        node_addr.to_string(),
        Some(dp),
    );
    let off_resp = build_gateway_router(off_state)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/agent/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"fallback"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(off_resp.status(), StatusCode::OK);
    let off_json: Value =
        serde_json::from_slice(&off_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(off_json["fallback"], "node_agent_sessions");

    wired.stop_background_jobs();
    uds_task.abort();
    node_task.abort();
    drop(wired);
    pg.cleanup().await;
}

/// Closure 1.6 E2E: Real Rust HTTP inference populates `credential_lifecycles`, writes gzipped
/// SHA-256 verified `evidence_files` on refusal & session snapshot, and accumulates DB-side
/// atomic `api_keys` sliding window usage without clobbering.
#[cfg(unix)]
#[tokio::test]
async fn closure_1_6_sideband_observability_evidence_and_atomic_windows_e2e() {
    use gateway_bin::DataplanePlatforms;

    let Some(pg) = TestPg::open("closure_1_6").await else {
        return;
    };
    let tmp = TempDir::new("closure-1-6");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false}"#,
    )
    .unwrap();

    let call_num = Arc::new(AtomicUsize::new(0));
    let call_num_srv = Arc::clone(&call_num);
    let mock_upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let n = call_num_srv.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    // Request 1: 200 OK with session_id -> triggers lifecycle + session_snapshot evidence
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": "msg_obs_ok",
                            "type": "message",
                            "role": "assistant",
                            "model": "claude-sonnet-4-6",
                            "content": [{"type": "text", "text": "obs ok"}],
                            "stop_reason": "end_turn",
                            "usage": { "input_tokens": 1000, "output_tokens": 500 }
                        })),
                    )
                } else {
                    // Request 2: 400 upstream refusal -> triggers refusal evidence + lifecycle 4xx
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "Output blocked by content filtering policy"
                            }
                        })),
                    )
                }
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_task = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let raw_key = "sk-e2e-obs-1-6";
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        ..Default::default()
    };

    seed_e2e_pg(&pg.pool, raw_key, &format!("http://{up_addr}")).await;
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS credential_lifecycles (
                    lifecycle_id TEXT PRIMARY KEY,
                    credential_key TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    auth_method TEXT NOT NULL DEFAULT 'oauth',
                    slot_id TEXT NOT NULL,
                    slot_code TEXT,
                    external_account_id TEXT,
                    email TEXT,
                    status TEXT NOT NULL DEFAULT 'active',
                    loaded_at TEXT NOT NULL,
                    first_used_at TEXT,
                    last_used_at TEXT,
                    ended_at TEXT,
                    end_reason TEXT,
                    active_since TEXT,
                    active_ms BIGINT NOT NULL DEFAULT 0,
                    last_state TEXT,
                    refresh_count BIGINT NOT NULL DEFAULT 0,
                    refresh_fail_count BIGINT NOT NULL DEFAULT 0,
                    last_refreshed_at TEXT,
                    requests BIGINT NOT NULL DEFAULT 0,
                    success_requests BIGINT NOT NULL DEFAULT 0,
                    error_requests BIGINT NOT NULL DEFAULT 0,
                    status_429_count BIGINT NOT NULL DEFAULT 0,
                    status_401_count BIGINT NOT NULL DEFAULT 0,
                    status_403_count BIGINT NOT NULL DEFAULT 0,
                    status_5xx_count BIGINT NOT NULL DEFAULT 0,
                    status_529_count BIGINT NOT NULL DEFAULT 0,
                    attempt_errors BIGINT NOT NULL DEFAULT 0,
                    input_tokens BIGINT NOT NULL DEFAULT 0,
                    output_tokens BIGINT NOT NULL DEFAULT 0,
                    cache_read_tokens BIGINT NOT NULL DEFAULT 0,
                    cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
                    total_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
                    actual_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
                    duration_ms_sum BIGINT NOT NULL DEFAULT 0,
                    ttft_ms_sum BIGINT NOT NULL DEFAULT 0,
                    ttft_count BIGINT NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    owner_user_id TEXT,
                    load_source TEXT,
                    end_detail TEXT,
                    actor TEXT
                );
                CREATE TABLE IF NOT EXISTS evidence_files (
                    evidence_id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    request_id TEXT NOT NULL,
                    account_id TEXT,
                    vm_id TEXT,
                    session_key TEXT,
                    status INTEGER,
                    error_code TEXT,
                    error_class TEXT,
                    path TEXT NOT NULL,
                    sha256 TEXT NOT NULL,
                    bytes BIGINT NOT NULL DEFAULT 0,
                    raw_bytes BIGINT NOT NULL DEFAULT 0,
                    hold INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    pinned_until TEXT,
                    pinned_at TEXT,
                    pin_reason TEXT,
                    unpinned_at TEXT,
                    unpinned_by TEXT
                );",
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

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-obs"),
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
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
    let app = build_gateway_router(state);

    // 1. Success request with metadata.user_id session -> session_snapshot + lifecycle + atomic window
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header("x-request-id", "req_obs_ok_1")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":false,"metadata":{"user_id":"user_dev1_account__session_sess_obs_1"},"messages":[{"role":"user","content":"normal prompt"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    // 2. Refusal request -> refusal evidence file + lifecycle error_requests
    let ref_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header("x-request-id", "req_obs_refusal_1")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":64,"stream":false,"metadata":{"user_id":"user_dev1_account__session_sess_obs_1"},"messages":[{"role":"user","content":"trigger refusal"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ref_resp.status(), StatusCode::BAD_REQUEST);

    wired.flush_scheduler_and_observability().await;
    wired
        .store
        .logs
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    wired
        .store
        .auth
        .drain_billing_with_timeout(Duration::from_secs(3))
        .await
        .unwrap();

    // Verify `credential_lifecycles` recorded request + tokens
    let (lc_reqs, lc_ok, lc_in, lc_out): (i64, i64, i64, i64) = {
        let client = pg.pool.get().await.unwrap();
        let r = client
            .query_one(
                "SELECT requests, success_requests, input_tokens, output_tokens
                 FROM credential_lifecycles WHERE slot_id = 'ep1'",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3))
    };
    assert!(
        lc_reqs >= 1,
        "expected lifecycle requests >= 1, got {lc_reqs}"
    );
    assert_eq!(lc_ok, 1);
    assert_eq!(lc_in, 1000);
    assert_eq!(lc_out, 500);

    // Verify `evidence_files` rows exist and their `.json.gz` payloads pass SHA-256 verification!
    let ev_rows: Vec<(String, String, String, String)> = {
        let client = pg.pool.get().await.unwrap();
        client
            .query(
                "SELECT evidence_id, kind, path, sha256 FROM evidence_files",
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect()
    };
    assert!(
        ev_rows.iter().any(|(_, k, _, _)| k == "session_snapshot"),
        "expected session_snapshot evidence row, got: {ev_rows:?}"
    );
    for (ev_id, _, _, _) in &ev_rows {
        let (_row, sha_ok, verified) = wired
            .store
            .observability
            .read_and_verify_evidence(ev_id)
            .await
            .unwrap()
            .expect("evidence row and gzip file must exist");
        assert!(sha_ok, "evidence file SHA-256 verification must pass");
        assert!(verified.is_object());
    }

    // Verify atomic DB-side sliding window columns (`usage_5h`, `usage_1d`, `usage_7d`) were populated
    let (u5h, u1d, u7d): (f64, f64, f64) = {
        let client = pg.pool.get().await.unwrap();
        let r = client
            .query_one(
                "SELECT usage_5h, usage_1d, usage_7d FROM api_keys WHERE id = 'ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1), r.get(2))
    };
    assert!(
        u5h > 0.0 && u1d > 0.0 && u7d > 0.0,
        "sliding windows must accumulate atomically: ({u5h}, {u1d}, {u7d})"
    );

    wired.stop_background_jobs();
    up_task.abort();
    drop(wired);
    pg.cleanup().await;
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_scope_admin_key_managed_proxy_vm_opus_and_503_observability() {
    use gateway_bin::{DataplanePlatforms, sync_runtime_vm_telemetry};
    use scheduler_proto::{AnthropicQuotaPolicy, AnthropicQuotaRules};

    let Some(pg) = TestPg::open("managed_proxy").await else {
        return;
    };
    let tmp = TempDir::new("managed-proxy-repro");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    let config_dir = tmp.path.join("config");
    let vm_dir = tmp.path.join("vms").join("vm-10");
    let vm_run_dir = vm_dir.join("run");
    let vm_claude_dir = vm_dir.join("cli-home").join(".claude");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&vm_run_dir).unwrap();
    fs::create_dir_all(&vm_claude_dir).unwrap();

    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false}"#,
    )
    .unwrap();

    // VM metadata on disk: managed egress `proxy_id` without inline `proxy.url` or `proxy_ready`.
    fs::write(
        tmp.path.join("vms").join("vm-10.json"),
        json!({
            "id": "vm-10",
            "status": "running",
            "platform": "anthropic",
            "dataplane": "worker",
            "schedulable": true,
            "proxy_id": "px-managed-1",
            "claude": {
                "account_uuid": "acct-mp-10"
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(vm_run_dir.join("worker.token"), "tok-mp-10").unwrap();
    fs::write(
        vm_claude_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-mock"}}"#,
    )
    .unwrap();

    let crag_sock = vm_run_dir.join("kernel.sock");
    let crag_listener = tokio::net::UnixListener::bind(&crag_sock).unwrap();
    let crag_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/messages",
            post(|_body: Bytes| async move {
                Json(json!({
                    "id": "msg_mp_ok",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-opus-5-5",
                    "content": [{ "type": "text", "text": "managed proxy ok" }],
                    "stop_reason": "end_turn",
                    "stop_sequence": null,
                    "usage": { "input_tokens": 120, "output_tokens": 30 }
                }))
            }),
        );
        while let Ok((stream, _)) = crag_listener.accept().await {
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

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());

    let raw_admin_key = "sk-kin-test-admin-key";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_admin_key, "http://127.0.0.1:1").await;

    // Configure `ak_e2e_1` as an admin-owned key with 0 pool bindings and `legacy_scope`.
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                r#"
                INSERT INTO users (id, email, username, role, status)
                VALUES ('usr_admin_1', 'admin@example.test', 'admin', 'admin', 'active');
                DELETE FROM api_key_pool_bindings;
                UPDATE api_keys
                SET user_id = 'usr_admin_1',
                    permission_tier = 'platform',
                    owner_id = NULL,
                    default_pool_id = NULL,
                    vm_pool_id = NULL,
                    pool_binding_mode = 'legacy_scope',
                    allowed_vms = '[]',
                    allowed_models = '[]'
                WHERE id = 'ak_e2e_1';
                "#,
            )
            .await
            .unwrap();
    }
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("managed_proxy_seed"));

    // Bootstrap `SchedulerEngine` identically to Node `SchedulerRuntime.buildConfigSnapshot`:
    // platform VM has `owner_id = "__platform__"`, `plan_tier = "pro"`, `fable_requires_max = true`,
    // and only virtual pools (`__virtual_claude__`), 0 custom pools.
    let anthropic_quota = AnthropicQuotaPolicy {
        quota: AnthropicQuotaRules {
            fable_requires_max: true,
            ..AnthropicQuotaRules::default()
        },
        ..AnthropicQuotaPolicy::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("node-7-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            anthropic_quota: Some(anthropic_quota),
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-10"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-10"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("__platform__")),
                    plan_tier: Some(CompactString::const_new("pro")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 5,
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
                },
                // Private tenant VM in the same virtual pool must NEVER receive platform/admin traffic!
                BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-tenant-private"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-tenant-private"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("usr_tenant_private")),
                    plan_tier: Some(CompactString::const_new("max_20x")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
                    auto_weight_tier: None,
                    sub_weight: 100,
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
                },
            ],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                queue_wait_ms: 0,
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-tenant-private"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-tenant-private"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 0,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-10"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-10"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm-10"),
            schedulable: Some(true),
            proxy_ready: Some(true),
            crag_license_ok: Some(true),
            ..Default::default()
        }],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    // Simulate the 5s `metadata_telemetry_syncer` tick running after Node's bootstrap.
    sync_runtime_vm_telemetry(wired.store.runtime_view.as_ref(), &engine);

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
    let app = build_gateway_router(state);

    // Phase A: `POST /v1/messages?beta=true` (`Go-http-client/2.0`, `claude-opus-5-5`)
    // MUST succeed with 200 OK instead of failing with 503 PoolExhausted!
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages?beta=true")
                .header("x-api-key", raw_admin_key)
                .header("x-request-id", "req_mp_ok_1")
                .header("user-agent", "Go-http-client/2.0")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-opus-5-5","max_tokens":64,"stream":false,"messages":[{"role":"user","content":"ping managed proxy"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let ok_status = ok_resp.status();
    let ok_bytes = ok_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        ok_status,
        StatusCode::OK,
        "expected 200 OK on virtual legacy_scope topology, got {ok_status}: {}",
        String::from_utf8_lossy(&ok_bytes)
    );
    let ok_json: Value = serde_json::from_slice(&ok_bytes).unwrap();
    assert_eq!(ok_json["content"][0]["text"], "managed proxy ok");

    // Phase B: Stop background flushers so we can deterministically inspect pending `live:recent`
    // sideband entries, then verify that when hosted Node marks `vm-10` unschedulable via
    // ControlPlane telemetry, `sync_runtime_vm_telemetry` does NOT resurrect it to `schedulable=true`,
    // `vm-tenant-private` remains blocked by `tenant_mismatch`, and the resulting 503 PoolExhausted
    // records BOTH `live:recent` AND `usage_logs` (zero silent 503!).
    wired.stop_background_jobs();
    let _ = wired.flush_scheduler_and_observability().await;

    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm-10"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("worker_offline"))),
                ..Default::default()
            }],
        },
    );
    sync_runtime_vm_telemetry(wired.store.runtime_view.as_ref(), &engine);

    let live_recent_before_503 = wired.store.logs.live_recent_enqueued_count();
    let err_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages?beta=true")
                .header("x-api-key", raw_admin_key)
                .header("x-request-id", "req_mp_503_obs")
                .header("user-agent", "Go-http-client/2.0")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-opus-5-5","max_tokens":64,"stream":false,"messages":[{"role":"user","content":"should record 503"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(err_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(err_resp.headers().contains_key(header::RETRY_AFTER));
    let err_body_bytes = err_resp.into_body().collect().await.unwrap().to_bytes();
    let err_json: Value = serde_json::from_slice(&err_body_bytes).unwrap();
    assert_eq!(err_json["error"]["code"], "pool_exhausted");

    // `GatewayLogSink` (single writer for `live:recent`) must have enqueued the 503 rejection entry!
    let live_recent_after_503 = wired.store.logs.live_recent_enqueued_count();
    assert!(
        live_recent_after_503 > live_recent_before_503,
        "expected live:recent entry in GatewayLogSink on 503 scheduler rejection (before={live_recent_before_503}, after={live_recent_after_503})"
    );

    wired.flush_scheduler_and_observability().await;
    wired
        .store
        .logs
        .drain(Duration::from_secs(3))
        .await
        .unwrap();

    let (st_503, code_503, uid_503, details_503): (
        i32,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = {
        let client = pg.pool.get().await.unwrap();
        let r = client
            .query_one(
                "SELECT status, error_code, user_id, error_details
                 FROM usage_logs WHERE request_id = 'req_mp_503_obs'",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3))
    };
    assert_eq!(st_503, 503);
    assert_eq!(code_503.as_deref(), Some("pool_exhausted"));
    assert_eq!(uid_503.as_deref(), Some("usr_admin_1"));
    let details_str = details_503.unwrap_or_default();
    assert!(
        details_str.contains("not_schedulable")
            && details_str.contains("worker_offline")
            && details_str.contains("tenant_mismatch"),
        "expected DecisionExplain excluded summary (not_schedulable + tenant_mismatch) in usage_logs.error_details, got: {details_str}"
    );

    wired.stop_background_jobs();
    crag_task.abort();
    drop(wired);
    pg.cleanup().await;
}

#[cfg(unix)]
#[tokio::test]
async fn multi_tier_key_acl_parity_blocks_pool_hijack_cross_family_resource_escalation_and_unauthorized_agent_sessions()
 {
    let Some(pg) = TestPg::open("multi_tier_acl").await else {
        return;
    };
    let tmp = TempDir::new("multi-tier-key-acl");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    let vms_dir = data_dir.join("vms").join("vm-crag-1");
    fs::create_dir_all(&vms_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("routing.json"), r#"{}"#).unwrap();
    fs::write(
        vms_dir.join("meta.json"),
        serde_json::to_vec(&json!({
            "id": "vm-crag-1",
            "dataplane": "crag",
            "crag_kernel_version": "2.1.0",
            "owner_id": "__platform__"
        }))
        .unwrap(),
    )
    .unwrap();

    let api_hits = Arc::new(AtomicUsize::new(0));
    let vip_hits = Arc::new(AtomicUsize::new(0));
    let api_hits_c = Arc::clone(&api_hits);
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let api_hits_c = Arc::clone(&api_hits_c);
                async move {
                    api_hits_c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "id": "msg_api_e2e",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{ "type": "text", "text": "api-channel-ok" }],
                        "stop_reason": "end_turn",
                        "usage": { "input_tokens": 12, "output_tokens": 4 }
                    }))
                }
            }),
        );
        axum::serve(api_listener, app).await.unwrap();
    });

    let vip_hits_c = Arc::clone(&vip_hits);
    let vip_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vip_addr = vip_listener.local_addr().unwrap();
    let vip_srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let vip_hits_c = Arc::clone(&vip_hits_c);
                async move {
                    vip_hits_c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "id": "msg_vip_e2e",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{ "type": "text", "text": "vip-hijacked" }],
                        "stop_reason": "end_turn",
                        "usage": { "input_tokens": 12, "output_tokens": 4 }
                    }))
                }
            }),
        );
        axum::serve(vip_listener, app).await.unwrap();
    });

    let raw_api_key = "sk-e2e-api-only-key";
    let raw_oai_key = "sk-e2e-openai-only-key";
    let raw_gem_res_key = "sk-e2e-gemini-resource-key";

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let cfg = GatewayConfig {
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::All,
        manage_node: false,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_api_key, &format!("http://{api_addr}")).await;

    let secret = resolve_api_key_hash_secret(None);
    let h_oai = hmac_sha256_hex(secret.as_bytes(), raw_oai_key.as_bytes());
    let h_gem_res = hmac_sha256_hex(secret.as_bytes(), raw_gem_res_key.as_bytes());
    let vip_url = format!("http://{vip_addr}");

    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                r#"
                DELETE FROM api_key_pool_bindings;
                UPDATE api_keys
                   SET category = 'api',
                       group_type = 'all',
                       permission_tier = 'resource',
                       api_endpoint_id = 'ep1',
                       allowed_endpoints = '["ep1"]'
                 WHERE id = 'ak_e2e_1';
                "#,
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_endpoints (id, name, disabled, base_url, protocol, body_policy) VALUES ('ep_vip', 'VIP Endpoint', 0, $1, 'anthropic', 'caller')",
                &[&vip_url],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, disabled) VALUES ('epk_vip', 'ep_vip', 'sk-vip-up', 0)",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, category, group_type, permission_tier)
                 VALUES ('ak_oai', 'oai', 'sk-oai-red', $1, 'active', 'oauth', 'openai', 'platform')",
                &[&h_oai],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, category, group_type, permission_tier, allowed_vms, allowed_gemini_envs)
                 VALUES ('ak_gem_res', 'gem-res', 'sk-gem-red', $1, 'active', 'oauth', 'all', 'resource', '[]', '[\"gem-1\"]')",
                &[&h_gem_res],
            )
            .await
            .unwrap();
    }

    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired.stop_background_jobs();
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("acl_e2e"));
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-acl-e2e"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-crag-1"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-crag-1"),
                    provider: Provider::Anthropic,
                    protocol: None,
                    owner_id: Some(CompactString::const_new("__platform__")),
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep1"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep1"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("__platform__")),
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep_vip"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep_vip"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("__platform__")),
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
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
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-crag-1"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-crag-1"),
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
                    id: CompactString::const_new("__virtual_api__"),
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("api_endpoint:ep_vip"),
                            node_type: NodeType::ApiEndpoint,
                            node_id: CompactString::const_new("ep_vip"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("api_endpoint:ep1"),
                            node_type: NodeType::ApiEndpoint,
                            node_id: CompactString::const_new("ep1"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_vip"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:ep_vip"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep_vip"),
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

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    );
    let app = build_gateway_router(state);

    // 1) Unbound `category = 'api'` resource key pinned to `ep1` routes to `__virtual_api__`,
    //    ignores spoofed `x-vm2api-pool: pool_vip`, and skips higher-weight `ep_vip`!
    let resp_api = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_api_key)
                .header("x-vm2api-pool", "pool_vip")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_api.status(), StatusCode::OK);
    assert_eq!(api_hits.load(Ordering::SeqCst), 1);
    assert_eq!(vip_hits.load(Ordering::SeqCst), 0);

    // 2) `category = 'api'` key calling `/v1/agent/sessions` -> 403 `agent_sessions_forbidden`
    let resp_agent_api = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/agent/sessions")
                .header("x-api-key", raw_api_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_agent_api.status(), StatusCode::FORBIDDEN);
    let body_agent_api: Value = serde_json::from_slice(
        &resp_agent_api
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(body_agent_api["error"]["code"], "agent_sessions_forbidden");

    // 3) `group_type = 'openai'` key calling `/v1/messages` & `/v1/agent/sessions` -> 403 `key_group_mismatch`
    for uri in ["/v1/messages", "/v1/agent/sessions"] {
        let payload = if uri == "/v1/messages" {
            r#"{"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#
        } else {
            r#"{"prompt":"hello"}"#
        };
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("x-api-key", raw_oai_key)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let v: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["error"]["code"], "key_group_mismatch");
    }

    // 4) Gemini-only `permission_tier = 'resource'` key (`allowed_vms = []`, `allowed_gemini_envs = ["gem-1"]`,
    //    `group_type = 'all'`) MUST NOT schedule onto `claude_vm:vm-crag-1` on `/v1/messages` OR `/v1/agent/sessions`!
    let resp_gem_res_msg = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_gem_res_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_gem_res_msg.status(), StatusCode::SERVICE_UNAVAILABLE);

    let resp_gem_res_agent = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/agent/sessions")
                .header("x-api-key", raw_gem_res_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_gem_res_agent.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v_agent: Value = serde_json::from_slice(
        &resp_gem_res_agent
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(v_agent["error"]["code"], "no_crag_agent_slot");

    api_srv.abort();
    vip_srv.abort();
    drop(wired);
    pg.cleanup().await;
}

#[tokio::test]
async fn e2e_daily_session_hydration_flush_and_sub_key_cooldown_persistence() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some(pg) = TestPg::open("p1_hydration").await else {
        return;
    };
    let tmp = TempDir::new("p1-hydration-subkey");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        serde_json::to_string(&json!({
            "quota": {
                "daily_session_gate": {
                    "enabled": true,
                    "reset_timezone": "UTC",
                    "tier_limits": { "default": 5, "pro": 5, "max_5x": 5, "max_20x": 5 }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 1) Local TCP upstream server that rejects sk-sub-bad with 401 and accepts sk-sub-good with 200.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = listener.local_addr().unwrap();
    let up_hits = Arc::new(AtomicUsize::new(0));
    let up_hits_srv = Arc::clone(&up_hits);
    let up_srv = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            up_hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req_str = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            let (status_line, body) = if idx == 0 {
                assert!(req_str.contains("x-api-key: sk-sub-bad"));
                (
                    "HTTP/1.1 401 Unauthorized",
                    r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
                )
            } else {
                assert!(req_str.contains("x-api-key: sk-sub-good"));
                (
                    "HTTP/1.1 200 OK",
                    r#"{"id":"msg_e2e_sk","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"e2e-subkey-ok"}],"stop_reason":"end_turn","usage":{"input_tokens":4,"output_tokens":2}}"#,
                )
            };
            let resp = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    // Seed PG18 DB + multi-subkey endpoint + vm_daily_session_creations BEFORE opening WiredGatewayRuntime.
    let cfg = GatewayConfig {
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::All,
        manage_node: false,
        ..Default::default()
    };
    let raw_key = "sk-e2e-p1-hydration";
    seed_e2e_pg(&pg.pool, raw_key, &format!("http://{up_addr}")).await;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                r#"
                UPDATE api_keys SET category = 'api', group_type = 'all' WHERE id = 'ak_e2e_1';
                DELETE FROM api_key_pool_bindings WHERE api_key_id = 'ak_e2e_1';
                INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default) VALUES ('ak_e2e_1', '__virtual_api__', 1);
                DELETE FROM api_endpoint_keys WHERE endpoint_id = 'ep1';
                INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, disabled, created_at)
                VALUES ('epk_bad', 'ep1', 'sk-sub-bad', 0, '2026-01-01T00:00:00Z'),
                       ('epk_good', 'ep1', 'sk-sub-good', 0, '2026-01-01T00:00:01Z');
                "#,
            )
            .await
            .unwrap();
        let now_i64 = now_ms as i64;
        client
            .execute(
                "INSERT INTO vm_daily_session_creations (platform, account_key, day_key, session_id, vm_id, created_at)
                 VALUES ('anthropic', 'vm-seeded', '2026-12-07', 'sess-preseeded', 'vm-seeded', $1)",
                &[&now_i64],
            )
            .await
            .unwrap();
    }

    // 2) First boot: WiredGatewayRuntime::open MUST hydrate pre-seeded `vm_daily_session_creations` into SchedulerEngine!
    let engine1 = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired1 = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine1))
        .await
        .unwrap();
    wired1.stop_background_jobs();
    assert!(
        engine1
            .continuing_node_keys_for_session("sess-preseeded", Some("anthropic"))
            .contains(&CompactString::const_new("claude_vm:vm-seeded")),
        "WiredGatewayRuntime::open must hydrate daily_session_creations at startup"
    );

    // Bootstrap engine1 with `claude_vm:vm-new` (daily gate enabled) + `api_endpoint:ep1`,
    // commit a lease for `sess-new`, flush, and verify persistence to SQLite!
    let anthropic_quota: scheduler_proto::AnthropicQuotaPolicy = serde_json::from_value(json!({
        "quota": {
            "daily_session_gate": {
                "enabled": true,
                "reset_timezone": "UTC",
                "tier_limits": { "default": 5, "pro": 5, "max_5x": 5, "max_20x": 5 }
            }
        }
    }))
    .unwrap();
    engine1.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p1-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            anthropic_quota: Some(anthropic_quota),
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("claude_vm:vm-new"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-new"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("max")),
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
                    account_session_key: Some(CompactString::const_new("vm-new")),
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                },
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
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm-new"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-new"),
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
                    id: CompactString::const_new("__virtual_api__"),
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
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    let acq = engine1
        .acquire(scheduler_proto::AcquireRequest {
            request_id: CompactString::const_new("req-daily-1"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep-p1-1"),
            min_config_version: 0,
            origin_pool_id: CompactString::const_new("__virtual_claude__"),
            jev_downgrade_pool_id: None,
            api_key_scope: scheduler_proto::ApiKeyScope {
                api_key_id: CompactString::const_new("ak_e2e_1"),
                pool_binding_mode: scheduler_proto::PoolBindingMode::LegacyScope,
                ..Default::default()
            },
            model: CompactString::const_new("claude-sonnet-4-6"),
            model_family: scheduler_proto::ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic"),
            machine_id: None,
            session_id: CompactString::const_new("sess-newly-committed"),
            legacy_session_id: None,
            session_id_source: Some(CompactString::const_new("explicit")),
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
        })
        .await
        .unwrap();
    let committed = engine1.commit(scheduler_proto::CommitRequest {
        lease_id: acq.lease_id.clone(),
    });
    assert!(committed.committed);
    let _ = engine1.release(
        serde_json::from_value::<scheduler_proto::ReleaseRequest>(json!({
            "lease_id": acq.lease_id,
            "outcome": "ok",
            "ttft_ms": 10,
            "tokens_used": 10
        }))
        .unwrap(),
    );
    let flushed = wired1.flush_scheduler_and_observability().await;
    assert!(flushed > 0, "expected daily_session_creations delta flush");

    // 3) Reopen runtime into fresh engine2 and confirm `sess-newly-committed` survived via PG18!
    drop(wired1);
    let engine2 = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired2 = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine2))
        .await
        .unwrap();
    wired2.stop_background_jobs();
    assert!(
        engine2
            .continuing_node_keys_for_session("sess-newly-committed", Some("anthropic"))
            .contains(&CompactString::const_new("claude_vm:vm-new")),
        "restarted runtime must hydrate committed daily_session_creations"
    );

    // 4) Sub-key rotation & DB cooldown persistence through WiredGatewayRuntime (`ApiDirectClient.with_runtime_view`).
    let ep_before = wired2.store.runtime_view.get_api_endpoint("ep1").unwrap();
    assert_eq!(ep_before.api_key_entries.len(), 2);

    // Force `ep1` request through `GatewayHttpState` / `FailoverRunner` via `/v1/messages` using `__virtual_api__`.
    engine2.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p1-2"),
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_api__"),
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
        ..Default::default()
    });
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(wired2.dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
    let app = build_gateway_router(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header("x-vm2api-pool", "__virtual_api__")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hello"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body_bytes).contains("e2e-subkey-ok"));
    assert_eq!(up_hits.load(Ordering::SeqCst), 2);

    // Cooldown for `epk_bad` MUST have been persisted into RuntimeViewStore!
    let ep_after = wired2.store.runtime_view.get_api_endpoint("ep1").unwrap();
    let bad_entry = ep_after
        .api_key_entries
        .iter()
        .find(|k| k.id == "epk_bad")
        .unwrap();
    assert!(
        bad_entry.cooldown_until_ms.is_some(),
        "epk_bad cooldown_until_ms should be persisted in RuntimeViewStore"
    );

    up_srv.abort();
    wired2.stop_background_jobs();
    drop(wired2);
    pg.cleanup().await;
}

async fn resp_json_and_status(resp: axum::response::Response) -> (StatusCode, HeaderValue, Value) {
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get(header::RETRY_AFTER)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static(""));
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, retry_after, val)
}

#[tokio::test]
async fn p2_key_gates_guards_and_warmup_intercept_e2e() {
    use gateway_bin::{DataplanePlatforms, GatewayRuntimeMeta};

    let tmp = TempDir::new("p2-gates");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"health_probe":{"intercept_warmup":true}}"#,
    )
    .unwrap();

    // Upstream Anthropic mock: `/v1/messages` with fast JSON & slow SSE (`/slow`) for concurrency gate testing.
    let ant_hits = Arc::new(AtomicUsize::new(0));
    let ant_hits_srv = Arc::clone(&ant_hits);
    let slow_tx = Arc::new(tokio::sync::Notify::new());
    let slow_gate = Arc::clone(&slow_tx);

    let mock_ant = Router::new().route(
        "/v1/messages",
        post(move |headers: axum::http::HeaderMap, body: Bytes| {
            let hits = Arc::clone(&ant_hits_srv);
            let gate = Arc::clone(&slow_gate);
            async move {
                hits.fetch_add(1, Ordering::Relaxed);
                let req_val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let hold = headers
                    .get("x-test-hold-sse")
                    .and_then(|v| v.to_str().ok())
                    .is_some();
                if hold {
                    let s = stream::unfold((true, Some(gate)), |(first, g)| async move {
                        if first {
                            Some((
                                Ok::<Bytes, Infallible>(Bytes::from(
                                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_hold\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                                )),
                                (false, g),
                            ))
                        } else if let Some(notify) = g {
                            notify.notified().await;
                            Some((
                                Ok(Bytes::from(
                                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"held\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                                )),
                                (false, None),
                            ))
                        } else {
                            None
                        }
                    });
                    return (
                        StatusCode::OK,
                        [(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        )],
                        Body::from_stream(s),
                    );
                }
                let is_stream = req_val.get("stream").and_then(Value::as_bool) == Some(true);
                if is_stream {
                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_p2_s\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":8,\"output_tokens\":0}}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    );
                    return (
                        StatusCode::OK,
                        [(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        )],
                        Body::from(sse),
                    );
                }
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    )],
                    Body::from(
                        json!({
                            "id": "msg_p2_1",
                            "type": "message",
                            "role": "assistant",
                            "model": "claude-sonnet-4-6",
                            "content": [{ "type": "text", "text": "upstream-ok" }],
                            "stop_reason": "end_turn",
                            "usage": { "input_tokens": 8, "output_tokens": 2 }
                        })
                        .to_string(),
                    ),
                )
            }
        }),
    );
    let ant_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ant_addr = ant_listener.local_addr().unwrap();
    let ant_srv = tokio::spawn(async move {
        let _ = axum::serve(ant_listener, mock_ant).await;
    });

    let Some(pg) = TestPg::open("p2_gates").await else {
        ant_srv.abort();
        return;
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired.stop_background_jobs();

    let raw_main = "sk-p2-main";
    let raw_exp = "sk-p2-expired";
    let raw_req_cap = "sk-p2-reqcap";
    let raw_rpm = "sk-p2-rpm";
    let raw_u1 = "sk-p2-conc-u1";
    let raw_u2 = "sk-p2-conc-u2";
    let ant_url = format!("http://{ant_addr}");
    seed_e2e_pg(&pg.pool, raw_main, &ant_url).await;

    let secret = resolve_api_key_hash_secret(None);
    let h_exp = hmac_sha256_hex(secret.as_bytes(), raw_exp.as_bytes());
    let h_req = hmac_sha256_hex(secret.as_bytes(), raw_req_cap.as_bytes());
    let h_rpm = hmac_sha256_hex(secret.as_bytes(), raw_rpm.as_bytes());
    let h_u1 = hmac_sha256_hex(secret.as_bytes(), raw_u1.as_bytes());
    let h_u2 = hmac_sha256_hex(secret.as_bytes(), raw_u2.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute("DELETE FROM api_key_pool_bindings;")
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO users (id, email, username, role, status, concurrency)
                 VALUES ('u_conc', 'c@test.local', 'conc', 'user', 'active', 1)",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, category, group_type, expires_at, quota_requests, quota_requests_used, rpm, max_concurrency, user_id)
                 VALUES
                 ('ak_exp', 'exp', 'k1', $1, 'active', 'all', 'all', '2020-01-01T00:00:00Z', 0, 0, 0, 4, NULL),
                 ('ak_req', 'req', 'k2', $2, 'active', 'all', 'all', '2099-01-01T00:00:00Z', 1, 0, 0, 4, NULL),
                 ('ak_rpm', 'rpm', 'k3', $3, 'active', 'all', 'all', NULL, 0, 0, 2, 4, NULL),
                 ('ak_u1', 'u1', 'k4', $4, 'active', 'all', 'all', NULL, 0, 0, 0, 4, 'u_conc'),
                 ('ak_u2', 'u2', 'k5', $5, 'active', 'all', 'all', NULL, 0, 0, 0, 4, 'u_conc')",
                &[&h_exp, &h_req, &h_rpm, &h_u1, &h_u2],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_endpoints (id, name, disabled, base_url, protocol, body_policy) VALUES ('ep_u', 'Tenant Endpoint', 0, $1, 'anthropic', 'caller')",
                &[&ant_url],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, disabled) VALUES ('epk_u', 'ep_u', 'sk-ant-u', 0)",
                &[],
            )
            .await
            .unwrap();
        client
            .batch_execute(
                "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default)
                 VALUES
                 ('ak_e2e_1', '__virtual_api__', 1),
                 ('ak_req', '__virtual_api__', 1),
                 ('ak_rpm', '__virtual_api__', 1),
                 ('ak_u1', '__virtual_api__', 1),
                 ('ak_u2', '__virtual_api__', 1);",
            )
            .await
            .unwrap();
    }
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("p2_gates"));
    wired
        .store
        .runtime_view
        .refresh_api_endpoints_from_db()
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p2-gates"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep1"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep1"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("__platform__")),
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("api_endpoint:ep_u"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep_u"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("u_conc")),
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 9,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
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
                },
            ],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_api__"),
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:ep1"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:ep_u"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep_u"),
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
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    )
    .with_internal_token("p2-internal-secret")
    .with_runtime_meta(GatewayRuntimeMeta {
        project_root: Some(tmp.path.clone()),
        data_dir: Some(data_dir.clone()),
        base_url: Some("https://gw.example.com".to_owned()),
        rewrite_enabled: true,
    });
    let app = build_gateway_router(state);

    // 1) `GET /health` Leader 200 & Standby 429; `GET /v1/meta`; `GET /v1/responses` -> 426
    let (st_h, _, v_h) = resp_json_and_status(
        app.clone()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_h, StatusCode::OK);
    assert_eq!(v_h["status"], "ok");
    assert_eq!(v_h["rewrite"], "on");

    let (st_meta, _, v_meta) = resp_json_and_status(
        app.clone()
            .oneshot(Request::get("/v1/meta").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_meta, StatusCode::OK);
    assert_eq!(v_meta["rewrite_default"], true);
    assert_eq!(v_meta["base_url"], "https://gw.example.com");
    assert_eq!(
        v_meta["endpoints"]["count_tokens"],
        "/v1/messages/count_tokens"
    );
    assert!(
        v_meta["features"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == "count_tokens")),
        "features must expose count_tokens by default"
    );

    let (st_426, _, v_426) = resp_json_and_status(
        app.clone()
            .oneshot(Request::get("/v1/responses").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_426, StatusCode::UPGRADE_REQUIRED);
    assert_eq!(v_426["error"]["code"], "websocket_upgrade_required");

    handover.set_role(GatewayRole::Standby);
    let (st_standby_h, _, _) = resp_json_and_status(
        app.clone()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_standby_h, StatusCode::OK);
    let (st_standby, _, v_standby) = resp_json_and_status(
        app.clone()
            .oneshot(Request::get("/v1/meta").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_standby, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v_standby["error"]["code"], "controller_standby");
    handover.set_role(GatewayRole::Leader);

    // 2) `POST /internal/v1/gateway/restoring`: 401 without token, 200 with token -> 429 guard on `/v1/messages`
    let st_unauth = app
        .clone()
        .oneshot(
            Request::post("/internal/v1/gateway/restoring")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"restoring":true}"#))
                .unwrap(),
        )
        .await
        .unwrap()
        .status();
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

    let (st_on, _, v_on) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/internal/v1/gateway/restoring")
                    .header("x-internal-token", "p2-internal-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"restoring":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_on, StatusCode::OK);
    assert_eq!(v_on["restoring"], true);

    let (st_rest, ra_rest, v_rest) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/messages")
                    .header("x-api-key", raw_main)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_rest, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(ra_rest, HeaderValue::from_static("1"));
    assert_eq!(v_rest["error"]["code"], "restore_in_progress");

    let _ = app
        .clone()
        .oneshot(
            Request::post("/internal/v1/gateway/restoring")
                .header("x-internal-token", "p2-internal-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"restoring":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // 3) `expires_at` 403 `api_key_expired`
    let (st_exp, _, v_exp) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/messages")
                    .header("x-api-key", raw_exp)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_exp, StatusCode::FORBIDDEN);
    assert_eq!(v_exp["error"]["code"], "api_key_expired");

    // 4) Anthropic `warmup-intercept` JSON & SSE (zero upstream hits, zero quota_requests deduction)
    //    followed by a counterexample (`tools` present) hitting upstream and billing `quota_requests_used` to 1!
    let hits_before_warmup = ant_hits.load(Ordering::Relaxed);
    let (st_w_json, _, v_w_json) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/messages")
                    .header("x-api-key", raw_req_cap)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":[{"type":"text","text":"Warmup"}]}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_w_json, StatusCode::OK);
    assert_eq!(v_w_json["content"][0]["text"], "New Conversation");
    assert_eq!(v_w_json["usage"]["output_tokens"], 2);
    assert_eq!(ant_hits.load(Ordering::Relaxed), hits_before_warmup);

    let resp_w_sse = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", raw_req_cap)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":32,"messages":[{"role":"user","content":[{"type":"text","text":"[SUGGESTION MODE: foo]"}]}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_w_sse.status(), StatusCode::OK);
    let sse_str = String::from_utf8(
        resp_w_sse
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_str.contains("event: message_start"));
    assert!(sse_str.contains("event: message_stop"));
    assert_eq!(ant_hits.load(Ordering::Relaxed), hits_before_warmup);

    // Non-warmup (with `tools`) reaches upstream and consumes the 1 allowed request -> 2nd hits `429 api_key_quota_exhausted`!
    let (st_q1, _, v_q1) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/messages")
                    .header("x-api-key", raw_req_cap)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"claude-sonnet-4-6","max_tokens":16,"tools":[{"name":"t","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"Warmup"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_q1, StatusCode::OK, "st_q1 body={v_q1}");
    assert_eq!(ant_hits.load(Ordering::Relaxed), hits_before_warmup + 1);

    let (st_q2, _, v_q2) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/messages")
                    .header("x-api-key", raw_req_cap)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_q2, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v_q2["error"]["code"], "api_key_quota_exhausted");

    // 5) `rpm = 2` sliding/window gate: 1st & 2nd OK, 3rd 429 `api_key_rate_limit` + `Retry-After`
    for i in 0..3 {
        let (st_r, ra_r, v_r) = resp_json_and_status(
            app.clone()
                .oneshot(
                    Request::post("/v1/messages")
                        .header("x-api-key", raw_rpm)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        if i < 2 {
            assert_eq!(st_r, StatusCode::OK, "rpm req {i} should succeed");
        } else {
            assert_eq!(st_r, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(v_r["error"]["code"], "api_key_rate_limit");
            assert!(!ra_r.is_empty());
        }
    }

    // 6) Shared `user_concurrency = 1` across `ak_u1` and `ak_u2`
    let held_resp = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", raw_u1)
                .header("x-test-hold-sse", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":16,"messages":[{"role":"user","content":"hold"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(held_resp.status(), StatusCode::OK);
    let mut held_body = held_resp.into_body().into_data_stream();
    use futures_util::StreamExt;
    let first_chunk = held_body.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first_chunk).contains("message_start"));

    // While `ak_u1` holds user slot 1/1, `ak_u2` fails closed with 429 `user_concurrency_limit`!
    let (st_uc, ra_uc, v_uc) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/messages")
                    .header("x-api-key", raw_u2)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"second"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_uc, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(ra_uc, HeaderValue::from_static("1"));
    assert_eq!(v_uc["error"]["code"], "user_concurrency_limit");

    // Release held SSE stream and confirm `ak_u2` now succeeds cleanly!
    slow_tx.notify_waiters();
    while held_body.next().await.is_some() {}
    drop(held_body);
    tokio::time::sleep(Duration::from_millis(25)).await;

    let (st_u2_ok, _, _) = resp_json_and_status(
        app.oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", raw_u2)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"after"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st_u2_ok, StatusCode::OK);

    ant_srv.abort();
    pg.cleanup().await;
}

#[tokio::test]
async fn p2_public_models_usage_self_quota_and_me_usage_e2e() {
    use gateway_bin::DataplanePlatforms;

    let Some(pg) = TestPg::open("p2_readonly").await else {
        return;
    };
    let tmp = TempDir::new("p2-readonly");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false}"#,
    )
    .unwrap();

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired.stop_background_jobs();

    let raw_all = "sk-p2-ro-all";
    let raw_oai = "sk-p2-ro-oai";
    let raw_exp = "sk-p2-ro-exp";
    let raw_dis = "sk-p2-ro-dis";
    seed_e2e_pg(&pg.pool, raw_all, "http://127.0.0.1:1").await;

    let secret = resolve_api_key_hash_secret(None);
    let h_oai = hmac_sha256_hex(secret.as_bytes(), raw_oai.as_bytes());
    let h_exp = hmac_sha256_hex(secret.as_bytes(), raw_exp.as_bytes());
    let h_dis = hmac_sha256_hex(secret.as_bytes(), raw_dis.as_bytes());

    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS accounts (id TEXT PRIMARY KEY, vm_id TEXT, extra TEXT, deleted_at TEXT);
                 DELETE FROM api_key_pool_bindings;",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO accounts (id, vm_id, extra, deleted_at)
                 VALUES ('acct_cl_1', 'vm1', '{\"headers\":{\"5h\":{\"utilization\":0.25,\"reset\":1999999999},\"7d\":{\"utilization\":0.10,\"reset\":1999999999}}}', NULL)",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, key_prefix, key_suffix, status, category, group_type, allowed_models, quota, quota_used, quota_requests, quota_requests_used, expires_at, created_at)
                 VALUES
                 ('ak_ro_oai', 'oai', 'k_o', $1, 'sk-vm-oai', '1111', 'active', 'oauth', 'openai', '[\"gpt-5.4*\"]', 10.0, 2.5, 5, 1, NULL, '2026-01-01T00:00:00Z'),
                 ('ak_ro_exp', 'exp', 'k_e', $2, 'sk-vm-exp', '2222', 'active', 'oauth', 'all', '[]', 10.0, 0.0, 0, 0, '2020-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                 ('ak_ro_dis', 'dis', 'k_d', $3, 'sk-vm-dis', '3333', 'disabled', 'oauth', 'all', '[]', 10.0, 0.0, 0, 0, NULL, '2026-01-01T00:00:00Z')",
                &[&h_oai, &h_exp, &h_dis],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO usage_logs (id, request_id, created_at, method, path, model, status, api_key_id, input_tokens, output_tokens, total_cost, actual_cost, duration_ms)
                 VALUES
                 ('ul1', 'rq1', '2026-06-15T12:00:00.000Z', 'POST', '/v1/messages', 'claude-sonnet-4-6', 200, 'ak_e2e_1', 100, 20, 0.5, 0.5, 50),
                 ('ul2', 'rq2', '2026-06-15T13:00:00.000Z', 'POST', '/v1/responses', 'gpt-5.4', 200, 'ak_e2e_1', 200, 40, 1.0, 1.0, 75)",
                &[],
            )
            .await
            .unwrap();
    }
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("p2_ro"));

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p2-ro"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm1"),
                provider: Provider::Anthropic,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm1"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm1"),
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
    let master_tok = "master-p2-token-secret";
    let mut dp = wired.dataplane.clone();
    dp.auth_store = gateway_store::GatewayAuthStore::new(
        wired.store.db.clone(),
        Arc::clone(&wired.store.cache),
        gateway_store::AuthStoreConfig {
            master_api_key: Some(master_tok.to_owned()),
            ..Default::default()
        },
    );
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(dp),
    );
    let app = build_gateway_router(state);

    // 1) Models endpoints (`/v1/models`, `/v1beta/models`, single-model, filtering, 404)
    let (st_m1, _, v_m1) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/models")
                    .header("x-api-key", raw_oai)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_m1, StatusCode::OK);
    let oai_ids: Vec<&str> = v_m1["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(oai_ids.contains(&"gpt-5.4"));
    assert!(!oai_ids.contains(&"claude-sonnet-4-6"));

    let (st_gb, _, v_gb) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1beta/models")
                    .header("x-api-key", raw_all)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_gb, StatusCode::OK);
    assert!(!v_gb["models"].as_array().unwrap().is_empty());

    let (st_single, _, v_single) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/models/claude-sonnet-4-6")
                    .header("x-api-key", raw_all)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_single, StatusCode::OK);
    assert_eq!(v_single["id"], "claude-sonnet-4-6");

    let (st_404, _, v_404) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/models/claude-sonnet-4-6")
                    .header("x-api-key", raw_oai)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_404, StatusCode::NOT_FOUND);
    assert_eq!(v_404["error"]["code"], "model_not_found");

    // 2) `GET /v1/usage`: invalid platform 400, group mismatch 403, Claude account window 200
    let (st_ubad, _, v_ubad) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/usage?platform=bad")
                    .header("x-api-key", raw_all)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_ubad, StatusCode::BAD_REQUEST);
    assert_eq!(v_ubad["error"]["code"], "invalid_platform");

    let (st_ugm, _, v_ugm) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/usage?platform=claude")
                    .header("x-api-key", raw_oai)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_ugm, StatusCode::FORBIDDEN);
    assert_eq!(v_ugm["error"]["code"], "key_group_mismatch");

    let (st_uok, _, v_uok) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/usage?platform=claude")
                    .header("x-api-key", raw_all)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_uok, StatusCode::OK);
    assert_eq!(v_uok["platform"], "anthropic");
    assert_eq!(v_uok["five_hour"]["utilization"], 25.0);

    // 3) `GET /v1/me/quota` & `GET /v1/me/usage` (master -> 400; disabled -> 401; expired -> 200 blocked_by; pagination & tz)
    let (st_master, _, v_master) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/me/quota")
                    .header("x-api-key", master_tok)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_master, StatusCode::BAD_REQUEST);
    assert_eq!(v_master["error"]["code"], "managed_key_required");
    let st_dis = app
        .clone()
        .oneshot(
            Request::get("/v1/me/quota")
                .header("x-api-key", raw_dis)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status();
    assert_eq!(st_dis, StatusCode::UNAUTHORIZED);

    let (st_meq_exp, _, v_meq_exp) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/me/quota")
                    .header("x-api-key", raw_exp)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_meq_exp, StatusCode::OK);
    assert_eq!(v_meq_exp["blocked_by"]["code"], "api_key_expired");

    let (st_meq_oai, _, v_meq_oai) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/me/quota")
                    .header("x-api-key", raw_oai)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_meq_oai, StatusCode::OK);
    assert_eq!(v_meq_oai["requests"]["remaining"], 4);

    // Cursor pagination & `invalid_cursor` 400 + timezone `America/New_York`
    let (st_mu1, _, v_mu1) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/me/usage?limit=1&tz=America/New_York")
                    .header("x-api-key", raw_all)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_mu1, StatusCode::OK);
    let cursor = v_mu1["recent"]["next_before"].as_str().unwrap();
    assert_eq!(v_mu1["recent"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(v_mu1["recent"]["items"][0]["request_id"], "rq2");

    let (st_mu2, _, v_mu2) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get(format!("/v1/me/usage?limit=1&before={cursor}"))
                    .header("x-api-key", raw_all)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_mu2, StatusCode::OK);
    assert_eq!(v_mu2["recent"]["items"][0]["request_id"], "rq1");

    let (st_badcur, _, v_badcur) = resp_json_and_status(
        app.oneshot(
            Request::get("/v1/me/usage?before=not_valid_b64!")
                .header("x-api-key", raw_all)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st_badcur, StatusCode::BAD_REQUEST);
    assert_eq!(v_badcur["error"]["code"], "invalid_cursor");
    pg.cleanup().await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_alpha_search_and_images_codex_gemini_multipart_e2e() {
    use gateway_bin::DataplanePlatforms;

    let tmp = TempDir::new("p2-actions");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"redaction":{"enabled":true,"custom_rules":[{"label":"SECRET","mode":"literal","pattern":"SECRET_P2_999"}]}}"#,
    )
    .unwrap();

    // 1) Mock Node `:8788` for platform-disabled fallback assertion (`codex=false` / `gemini=false`)
    let mock_node = Router::new()
        .route(
            "/v1/alpha/search",
            post(|| async { (StatusCode::OK, Json(json!({ "via": "node-fallback" }))) }),
        )
        .route(
            "/v1/images/generations",
            post(|| async {
                (
                    StatusCode::OK,
                    Json(json!({ "via": "node-images-fallback" })),
                )
            }),
        );
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = node_listener.local_addr().unwrap();
    let node_srv = tokio::spawn(async move {
        let _ = axum::serve(node_listener, mock_node).await;
    });

    // 2) Mock `codex-kernel.sock` handling `cvm_fail` (429 failover) & `cvm_ok` (200 search / images)
    let codex_sock = run_dir.join("codex-kernel.sock");
    let codex_captured = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
    let codex_cap_srv = Arc::clone(&codex_captured);
    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();
    let codex_srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/accounts/{acct}/ops/{op}",
            post(
                move |axum::extract::Path((acct, op)): axum::extract::Path<(String, String)>,
                      body: Bytes| {
                    let cap = Arc::clone(&codex_cap_srv);
                    async move {
                        let env_json: Value = serde_json::from_slice(&body).unwrap();
                        cap.lock().unwrap().push((format!("{acct}:{op}"), env_json.clone()));
                        if acct == "cvm_fail" {
                            return (
                                StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({ "error": { "code": "rate_limit", "message": "busy" } })),
                            );
                        }
                        if op == "search" {
                            let q = env_json["body"]["query"].as_str().unwrap_or("");
                            return (
                                StatusCode::OK,
                                Json(json!({ "results": [{ "snippet": format!("Found {q}") }] })),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "data": [{ "b64_json": "iVBORw0KGgo=" }],
                                "usage": {
                                    "input_tokens": 50,
                                    "output_tokens": 100,
                                    "input_tokens_details": { "text_tokens": 50, "image_tokens": 0 },
                                    "output_tokens_details": { "text_tokens": 0, "image_tokens": 100 }
                                }
                            })),
                        )
                    }
                },
            ),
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

    // 3) Mock `craggemini.sock` for Gemini Images (`generations` & `edits`)
    let gem_sock = run_dir.join("craggemini.sock");
    let gem_captured = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
    let gem_cap_srv = Arc::clone(&gem_captured);
    let gem_listener = tokio::net::UnixListener::bind(&gem_sock).unwrap();
    let gem_srv = tokio::spawn(async move {
        let app = Router::new()
            .route(
                "/internal/v1/images/{op}",
                post(move |axum::extract::Path(op): axum::extract::Path<String>, body: Bytes| {
                    let cap = Arc::clone(&gem_cap_srv);
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        cap.lock().unwrap().push((op, v));
                        (
                            StatusCode::OK,
                            Json(json!({
                                "data": [{ "b64_json": "R0lGODlh" }],
                                "usage": {
                                    "input_tokens": 20,
                                    "output_tokens": 80,
                                    "input_tokens_details": { "text_tokens": 20, "image_tokens": 0 },
                                    "output_tokens_details": { "text_tokens": 0, "image_tokens": 80 }
                                }
                            })),
                        )
                    }
                }),
            );
        while let Ok((stream, _)) = gem_listener.accept().await {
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

    let Some(pg) = TestPg::open("p2_actions").await else {
        node_srv.abort();
        codex_srv.abort();
        gem_srv.abort();
        return;
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired.stop_background_jobs();

    let raw_all = "sk-p2-act-all";
    let raw_ant = "sk-p2-act-ant";
    let raw_free_only = "sk-p2-act-free";
    let raw_rpm1 = "sk-p2-act-rpm1";
    seed_e2e_pg(&pg.pool, raw_all, "http://127.0.0.1:1").await;
    let secret = resolve_api_key_hash_secret(None);
    let h_ant = hmac_sha256_hex(secret.as_bytes(), raw_ant.as_bytes());
    let h_free = hmac_sha256_hex(secret.as_bytes(), raw_free_only.as_bytes());
    let h_rpm1 = hmac_sha256_hex(secret.as_bytes(), raw_rpm1.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute("DELETE FROM api_key_pool_bindings;")
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, category, group_type, allowed_vms, rpm)
                 VALUES
                 ('ak_ant', 'ant', 'k_ant', $1, 'active', 'oauth', 'anthropic', '[]', 0),
                 ('ak_free', 'free', 'k_free', $2, 'active', 'oauth', 'openai', '[\"cvm_free\"]', 0),
                 ('ak_rpm1', 'rpm1', 'k_rpm1', $3, 'active', 'oauth', 'all', '[]', 1)",
                &[&h_ant, &h_free, &h_rpm1],
            )
            .await
            .unwrap();
    }
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("p2_act"));

    // Seed runtime VM records on disk before refreshing SnapshotStore? `BootstrapRequest` sets nodes;
    // let's put account mappings in `data/vms/{cvm_fail,cvm_ok,cvm_free}.json` so `load_vm` finds `account_id` + `plan_type`!
    let vms_dir = tmp.path.join("vms");
    fs::create_dir_all(&vms_dir).unwrap();
    let codex_sock_str = codex_sock.to_string_lossy().to_string();
    fs::write(
        vms_dir.join("cvm_fail.json"),
        json!({"id":"cvm_fail","account_type":"codex","kernel_socket":&codex_sock_str,"codex":{"chatgpt_account_id":"acct_fail","plan_type":"plus"}}).to_string(),
    )
    .unwrap();
    fs::write(
        vms_dir.join("cvm_ok.json"),
        json!({"id":"cvm_ok","account_type":"codex","kernel_socket":&codex_sock_str,"codex":{"chatgpt_account_id":"acct_ok","plan_type":"pro"}}).to_string(),
    )
    .unwrap();
    fs::write(
        vms_dir.join("cvm_free.json"),
        json!({"id":"cvm_free","account_type":"codex","kernel_socket":&codex_sock_str,"codex":{"chatgpt_account_id":"acct_free","plan_type":"free"}}).to_string(),
    )
    .unwrap();
    wired.store.runtime_view.refresh_files_now();

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p2-act"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm_fail"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm_fail"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("plus")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm_ok"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm_ok"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("pro")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 8,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm_free"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm_free"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("free")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 5,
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
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("codex_vm:cvm_fail"),
                            node_type: NodeType::CodexVm,
                            node_id: CompactString::const_new("cvm_fail"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("codex_vm:cvm_ok"),
                            node_type: NodeType::CodexVm,
                            node_id: CompactString::const_new("cvm_ok"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("codex_vm:cvm_free"),
                            node_type: NodeType::CodexVm,
                            node_id: CompactString::const_new("cvm_free"),
                            enabled: true,
                            member_role: MemberRole::Standby,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 3,
                        },
                    ],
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

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app_fallback = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::All,
            node_addr.to_string(),
            Some(wired.dataplane.clone()),
        )
        .with_dataplane_platforms(DataplanePlatforms {
            anthropic: true,
            codex: false,
            gemini: true,
            api: true,
        }),
    );
    let (st_fb, _, v_fb) = resp_json_and_status(
        app_fallback
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-api-key", raw_all)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-5.4","query":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_fb, StatusCode::OK);
    assert_eq!(v_fb["via"], "node-fallback");

    let app = build_gateway_router(GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        node_addr.to_string(),
        Some(wired.dataplane.clone()),
    ));

    // A) Search rejections & failover + redaction roundtrip
    let (st_sgm, _, v_sgm) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-api-key", raw_ant)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-5.4","query":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_sgm, StatusCode::FORBIDDEN);
    assert_eq!(v_sgm["error"]["code"], "key_group_mismatch");

    let (st_smr, _, v_smr) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-api-key", raw_all)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_smr, StatusCode::BAD_REQUEST);
    assert_eq!(v_smr["error"]["code"], "model_required");

    let (st_sok, _, v_sok) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-request-id", "search-retry")
                    .header("x-codex-installation-id", "11111111-2222-4333-8444-555555555555")
                    .header("x-codex-turn-metadata", r#"{"installation_id":"22222222-2222-4333-8444-555555555555","log_id":"private-log","turn_id":"first-turn"}"#)
                    .header("x-api-key", raw_all)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"gpt-5.4","query":"Lookup SECRET_P2_999","prompt_cache_key":"drop-me","store":false,"log_id":"private-log","machine_id":"private-machine"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_sok, StatusCode::OK);
    // Secret restored on response!
    assert_eq!(v_sok["results"][0]["snippet"], "Found Lookup SECRET_P2_999");
    {
        let cap = codex_captured.lock().unwrap();
        assert_eq!(cap.len(), 2, "expected failover cvm_fail -> cvm_ok");
        assert_eq!(cap[0].0, "cvm_fail:search");
        assert_eq!(cap[1].0, "cvm_ok:search");
        for (_, envelope) in cap.iter() {
            assert_eq!(envelope["request_id"], "search-retry");
            let turn: Value = serde_json::from_str(
                envelope["headers"]["x-codex-turn-metadata"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                turn["installation_id"],
                "22222222-2222-4333-8444-555555555555"
            );
            assert!(turn.get("log_id").is_none());
            assert!(envelope["body"].get("log_id").is_none());
            assert!(envelope["body"].get("machine_id").is_none());
            assert!(
                !envelope
                    .to_string()
                    .contains("11111111-2222-4333-8444-555555555555")
            );
        }
        assert!(cap[1].1["body"].get("prompt_cache_key").is_none());
        assert!(cap[1].1["body"].get("store").is_none());
        assert!(
            !cap[1].1["body"]["query"]
                .as_str()
                .unwrap()
                .contains("SECRET_P2_999")
        );
    }

    // B) Images: Free-plan Codex exclusion (403 `image_generation_unavailable`)
    let (st_free, _, v_free) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", raw_free_only)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-image-2","prompt":"sunset"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_free,
        StatusCode::FORBIDDEN,
        "st_free v_free={v_free} cap={:?}",
        codex_captured
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| k.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(v_free["error"]["code"], "image_generation_unavailable");

    // C) Images: Codex PNG multipart edit OK vs GIF multipart rejected (400 `invalid_image_edit`)
    let build_multipart = |mime_magic: &[u8], model: &str| {
        let mut out = Vec::new();
        out.extend_from_slice(
            b"--bndry1\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n",
        );
        out.extend_from_slice(model.as_bytes());
        out.extend_from_slice(
            b"\r\n--bndry1\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nedit it\r\n",
        );
        out.extend_from_slice(b"--bndry1\r\nContent-Disposition: form-data; name=\"image\"; filename=\"img.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n");
        out.extend_from_slice(mime_magic);
        out.extend_from_slice(b"\r\n--bndry1--\r\n");
        out
    };
    let png_magic = &[0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x01];
    let gif_magic = b"GIF89a\x01\x00\x01\x00";

    let (st_codex_gif, _, v_codex_gif) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/images/edits")
                    .header("x-api-key", raw_all)
                    .header(header::CONTENT_TYPE, "multipart/form-data; boundary=bndry1")
                    .body(Body::from(build_multipart(gif_magic, "gpt-image-2")))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_codex_gif, StatusCode::BAD_REQUEST);
    assert_eq!(v_codex_gif["error"]["code"], "invalid_image_edit");

    let (st_codex_png, _, _) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/images/edits")
                    .header("x-api-key", raw_all)
                    .header(header::CONTENT_TYPE, "multipart/form-data; boundary=bndry1")
                    .body(Body::from(build_multipart(png_magic, "gpt-image-2")))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_codex_png, StatusCode::OK);
    assert_eq!(
        codex_captured.lock().unwrap().last().unwrap().0,
        "cvm_ok:images_edit"
    );

    // D) Gemini Images: `generations` + multipart GIF `edits` routed to `craggemini.sock`
    let (st_gem_gen, _, v_gem_gen) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", raw_all)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"gemini-3.1-flash-image","prompt":"neon city"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_gem_gen, StatusCode::OK);
    assert_eq!(v_gem_gen["data"][0]["b64_json"], "R0lGODlh");

    let (st_gem_gif, _, _) = resp_json_and_status(
        app.oneshot(
            Request::post("/v1/images/edits")
                .header("x-api-key", raw_all)
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=bndry1")
                .body(Body::from(build_multipart(
                    gif_magic,
                    "gemini-3.1-flash-image",
                )))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st_gem_gif, StatusCode::OK);
    {
        let gc = gem_captured.lock().unwrap();
        assert_eq!(gc.len(), 2);
        assert_eq!(gc[0].0, "generations");
        assert_eq!(gc[1].0, "edits");
        assert!(
            gc[1].1["images"][0]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/gif;base64,")
        );
    }

    // E) Mixed-platform fallback (`gemini=false, codex=true`) on `/v1/images/generations` must proxy to Node
    // BEFORE `check_and_incr_rpm`, so an `rpm=1` key still has its full 1 RPM slot for Rust Codex afterward.
    let app_gem_off = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::All,
            node_addr.to_string(),
            Some(wired.dataplane.clone()),
        )
        .with_dataplane_platforms(DataplanePlatforms {
            anthropic: true,
            codex: true,
            gemini: false,
            api: true,
        }),
    );
    // Read-only `/v1/models` and `/v1/usage` must peek RPM without burning `raw_rpm1`'s 1/min slot.
    for uri in ["/v1/models", "/v1/usage?platform=openai"] {
        let (st_ro, _, _) = resp_json_and_status(
            app_gem_off
                .clone()
                .oneshot(
                    Request::get(uri)
                        .header("x-api-key", raw_rpm1)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st_ro, StatusCode::OK, "read-only {uri} must not burn RPM");
    }
    let (st_gem_fb, _, v_gem_fb) = resp_json_and_status(
        app_gem_off
            .clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", raw_rpm1)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"gemini-3.1-flash-image","prompt":"fallback"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_gem_fb, StatusCode::OK);
    assert_eq!(v_gem_fb["via"], "node-images-fallback");
    let (st_rpm1_ok, _, _) = resp_json_and_status(
        app_gem_off
            .clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", raw_rpm1)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-image-2","prompt":"after-fb"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_rpm1_ok, StatusCode::OK);
    let (st_rpm1_hit, _, v_rpm1_hit) = resp_json_and_status(
        app_gem_off
            .clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", raw_rpm1)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-image-2","prompt":"exceeded"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_rpm1_hit, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v_rpm1_hit["error"]["code"], "api_key_rate_limit");
    let (st_ro_capped, _, v_ro_capped) = resp_json_and_status(
        app_gem_off
            .oneshot(
                Request::get("/v1/models")
                    .header("x-api-key", raw_rpm1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_ro_capped, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v_ro_capped["error"]["code"], "api_key_rate_limit");

    // Verify usage logs written for both `codex-search` & `gemini-images`!
    wired.flush_scheduler_and_observability().await;
    let _ = wired.store.logs.flush_one_batch().await;
    let vias: Vec<String> = {
        let client = pg.pool.get().await.unwrap();
        let search = client
            .query_one(
                "SELECT inbound_device_id FROM usage_logs WHERE request_id = 'search-retry'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            search.get::<_, Option<&str>>(0),
            Some("11111111-2222-4333-8444-555555555555")
        );
        let rows = client
            .query("SELECT via FROM usage_logs ORDER BY created_at ASC", &[])
            .await
            .unwrap();
        rows.into_iter()
            .filter_map(|r| r.get::<_, Option<String>>(0))
            .collect()
    };
    assert!(vias.iter().any(|v| v == "codex-search"), "vias={vias:?}");
    assert!(vias.iter().any(|v| v == "codex-images"), "vias={vias:?}");
    assert!(vias.iter().any(|v| v == "gemini-images"), "vias={vias:?}");

    node_srv.abort();
    codex_srv.abort();
    gem_srv.abort();
    pg.cleanup().await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_codex_slow_env_generation_enforces_action_deadline_without_node_strike() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, MASTER_API_KEY_ID, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
        StoreError, UsageLogRow, VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CodexUdsClient, CragUdsClient,
        FailoverRunner, PriceCatalog,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use tokio::net::UnixListener;

    struct AllowAll;
    impl CragLicenseVerifier for AllowAll {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct LocalFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: Arc<RoutingSnapshot>,
    }
    impl FleetSnapshotStore for LocalFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing)
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    struct SlowExtraAuth {
        key: ApiKeyAuthRecord,
        extra_delay: Duration,
    }
    #[async_trait]
    impl AuthStore for SlowExtraAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok((raw_key == "sk-p2-deadline-test").then(|| self.key.clone()))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }
        async fn load_account_extra_json(
            &self,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<Option<Value>, StoreError> {
            tokio::time::sleep(self.extra_delay).await;
            Ok(Some(json!({ "codex": { "env_generation": 2 } })))
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    let tmp = TempDir::new("p2-codex-slow-env-gen");
    let codex_sock = tmp.path.join("codex-kernel.sock");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = UnixListener::bind(&codex_sock).unwrap();
    let srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/accounts/{acct}/ops/{op}",
            post(move || {
                let h = Arc::clone(&hits_srv);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, Json(json!({ "results": [] })))
                }
            }),
        );
        while let Ok((stream, _)) = listener.accept().await {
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

    let mut vms = HashMap::new();
    vms.insert(
        "cvm-slow-db".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("cvm-slow-db"),
            node_key: CompactString::const_new("codex_vm:cvm-slow-db"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("crag"),
            kernel_socket: Some(codex_sock),
            account_id: Some(CompactString::const_new("acct_slow_db")),
            plan_tier: Some(CompactString::const_new("plus")),
            schedulable: true,
            proxy_ready: true,
            model_denied_until: BTreeMap::new(),
            model_states: BTreeMap::new(),
            ..Default::default()
        }),
    );
    let routing = Arc::new(RoutingSnapshot {
        version: 1,
        loaded_at_ms: 1,
        raw: json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 120,
                "first_byte_timeout_ms": 5000,
                "stream_idle_timeout_ms": 5000
            }
        }),
    });
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(LocalFleet { vms, routing });
    let auth: Arc<dyn AuthStore> = Arc::new(SlowExtraAuth {
        key: ApiKeyAuthRecord {
            id: CompactString::const_new(MASTER_API_KEY_ID),
            role: CompactString::const_new("master"),
            status: CompactString::const_new("active"),
            ..Default::default()
        },
        extra_delay: Duration::from_millis(800),
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p2-dl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("codex_vm:cvm-slow-db"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("cvm-slow-db"),
                provider: Provider::Openai,
                protocol: None,
                owner_id: None,
                plan_tier: Some(CompactString::const_new("plus")),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("codex_vm:cvm-slow-db"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm-slow-db"),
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
        ..Default::default()
    });

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::new(AllowAll),
    ));
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            Arc::clone(&fleet),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            api_direct,
        )
        .with_codex_client(codex_client),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::All,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    let t0 = std::time::Instant::now();
    let (status, _, body) = resp_json_and_status(
        app.oneshot(
            Request::post("/v1/alpha/search")
                .header("x-api-key", "sk-p2-deadline-test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gpt-5.4","query":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    let elapsed = t0.elapsed();
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "body={body}");
    assert!(
        elapsed < Duration::from_millis(650),
        "slow DB env_generation lookup must respect 120ms action_deadline, took {elapsed:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(
        engine.node_health_snapshot("codex_vm:cvm-slow-db"),
        (0, 0, false, 0),
        "pre-dispatch DB timeout must release_aborted WITHOUT penalizing healthy node"
    );

    srv.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn p2_codex_and_gemini_actions_respect_max_account_switches_zero() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, MASTER_API_KEY_ID, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
        StoreError, UsageLogRow, VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CodexUdsClient, CragGeminiClient,
        CragUdsClient, FailoverRunner, PriceCatalog,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use tokio::net::UnixListener;

    struct AllowAll;
    impl CragLicenseVerifier for AllowAll {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct LocalFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: Arc<RoutingSnapshot>,
    }
    impl FleetSnapshotStore for LocalFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing)
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    struct SimpleAuth {
        key: ApiKeyAuthRecord,
    }
    #[async_trait]
    impl AuthStore for SimpleAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok((raw_key == "sk-p2-noswitch-test").then(|| self.key.clone()))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    let tmp = TempDir::new("p2-max-switches-zero");
    let codex_sock = tmp.path.join("codex-kernel.sock");
    let gem_sock = tmp.path.join("craggemini.sock");

    let codex_s1_hits = Arc::new(AtomicUsize::new(0));
    let codex_s2_hits = Arc::new(AtomicUsize::new(0));
    let cs1 = Arc::clone(&codex_s1_hits);
    let cs2 = Arc::clone(&codex_s2_hits);
    let codex_listener = UnixListener::bind(&codex_sock).unwrap();
    let codex_srv =
        tokio::spawn(async move {
            let app = Router::new().route(
            "/internal/v1/accounts/{acct}/ops/{op}",
            post(move |axum::extract::Path((acct, _op)): axum::extract::Path<(String, String)>| {
                let s1 = Arc::clone(&cs1);
                let s2 = Arc::clone(&cs2);
                async move {
                    if acct == "cvm-1" {
                        s1.fetch_add(1, Ordering::SeqCst);
                    } else if acct == "cvm-2" {
                        s2.fetch_add(1, Ordering::SeqCst);
                    }
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "error": { "code": "upstream_busy", "message": "busy" } })),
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

    let gem_s1_hits = Arc::new(AtomicUsize::new(0));
    let gem_s2_hits = Arc::new(AtomicUsize::new(0));
    let gs1 = Arc::clone(&gem_s1_hits);
    let gs2 = Arc::clone(&gem_s2_hits);
    let gem_listener = UnixListener::bind(&gem_sock).unwrap();
    let gem_srv =
        tokio::spawn(async move {
            let app = Router::new().route(
                "/infer-admit",
                post(|| async { axum::Json(json!({"allowed":true})) }),
            );
            let app = app.route(
            "/internal/v1/accounts/{acct}/images/{op}",
            post(move |axum::extract::Path((acct, _op)): axum::extract::Path<(String, String)>| {
                let s1 = Arc::clone(&gs1);
                let s2 = Arc::clone(&gs2);
                async move {
                    if acct == "gacct_1" {
                        s1.fetch_add(1, Ordering::SeqCst);
                    } else if acct == "gacct_2" {
                        s2.fetch_add(1, Ordering::SeqCst);
                    }
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "error": { "code": "upstream_busy", "message": "busy" } })),
                    )
                }
            }),
        );
            while let Ok((stream, _)) = gem_listener.accept().await {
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

    let mut vms = HashMap::new();
    for (id, nk, acct, pt, dt) in [
        ("cvm-1", "codex_vm:cvm-1", "acct_1", Some("plus"), "crag"),
        ("cvm-2", "codex_vm:cvm-2", "acct_2", Some("pro"), "crag"),
        ("genv-1", "gemini_env:genv-1", "gacct_1", None, "gemini"),
        ("genv-2", "gemini_env:genv-2", "gacct_2", None, "gemini"),
    ] {
        vms.insert(
            id.to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::from(id),
                node_key: CompactString::from(nk),
                status: CompactString::const_new("running"),
                dataplane: CompactString::from(dt),
                kernel_socket: Some(if dt == "gemini" {
                    gem_sock.clone()
                } else {
                    codex_sock.clone()
                }),
                account_id: Some(CompactString::from(acct)),
                plan_tier: pt.map(CompactString::from),
                schedulable: true,
                proxy_ready: true,
                model_denied_until: BTreeMap::new(),
                model_states: BTreeMap::new(),
                ..Default::default()
            }),
        );
    }

    let routing = Arc::new(RoutingSnapshot {
        version: 1,
        loaded_at_ms: 1,
        raw: json!({
            "failover": {
                "max_account_switches": 0,
                "max_total_attempts": 12,
                "total_retry_deadline_ms": 5000,
                "first_byte_timeout_ms": 3000,
                "stream_idle_timeout_ms": 3000
            },
            "gemini": {
                "failover": {
                    "max_account_switches": 0
                }
            }
        }),
    });
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(LocalFleet { vms, routing });
    let auth: Arc<dyn AuthStore> = Arc::new(SimpleAuth {
        key: ApiKeyAuthRecord {
            id: CompactString::const_new(MASTER_API_KEY_ID),
            role: CompactString::const_new("master"),
            status: CompactString::const_new("active"),
            ..Default::default()
        },
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p2-zero"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm-1"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm-1"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("plus")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm-2"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm-2"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("pro")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 5,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-1"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-2"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-2"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 5,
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
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("codex_vm:cvm-1"),
                            node_type: NodeType::CodexVm,
                            node_id: CompactString::const_new("cvm-1"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("codex_vm:cvm-2"),
                            node_type: NodeType::CodexVm,
                            node_id: CompactString::const_new("cvm-2"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("gemini_env:genv-1"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-1"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("gemini_env:genv-2"),
                            node_type: NodeType::GeminiEnv,
                            node_id: CompactString::const_new("genv-2"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: None,
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::new(AllowAll),
    ));
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let gemini_client = Arc::new(
        CragGeminiClient::new(
            tmp.path.clone(),
            Arc::clone(&fleet),
            Arc::clone(&api_direct),
        )
        .with_host_socket(gem_sock.clone())
        .with_craggemini_socket(gem_sock),
    );
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            Arc::clone(&fleet),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            api_direct,
        )
        .with_codex_client(codex_client)
        .with_gemini_client(gemini_client),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::All,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    // 1) Codex Search with max_account_switches=0 -> hits only cvm-1, NEVER cvm-2
    let (st_search, _, _) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-api-key", "sk-p2-noswitch-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-5.4","query":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_search, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(codex_s1_hits.load(Ordering::SeqCst), 1);
    assert_eq!(codex_s2_hits.load(Ordering::SeqCst), 0);

    // Reset node health so cvm-1 stays eligible, then test Codex Images
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("codex_vm:cvm-1"),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });
    let (st_cimg, _, _) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", "sk-p2-noswitch-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-image-2","prompt":"sunset"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_cimg, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(codex_s1_hits.load(Ordering::SeqCst), 2);
    assert_eq!(codex_s2_hits.load(Ordering::SeqCst), 0);

    // 2) Gemini Images with gemini.failover.max_account_switches=0 -> hits only gacct_1, NEVER gacct_2
    let (st_gimg, _, _) = resp_json_and_status(
        app.oneshot(
            Request::post("/v1/images/generations")
                .header("x-api-key", "sk-p2-noswitch-test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"gemini-3.1-flash-image","prompt":"neon city"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st_gimg, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(gem_s1_hits.load(Ordering::SeqCst), 1);
    assert_eq!(gem_s2_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    codex_srv.abort();
    gem_srv.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn p2_codex_and_gemini_actions_enforce_inner_timeout_and_dripping_body_deadline() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, MASTER_API_KEY_ID, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
        StoreError, UsageLogRow, VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CodexUdsClient, CragGeminiClient,
        CragUdsClient, FailoverRunner, PriceCatalog,
    };
    use parking_lot::RwLock;
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use tokio::net::UnixListener;

    struct AllowAll;
    impl CragLicenseVerifier for AllowAll {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct MutFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for MutFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing.read())
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    struct SimpleAuth {
        key: ApiKeyAuthRecord,
    }
    #[async_trait]
    impl AuthStore for SimpleAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok((raw_key == "sk-p2-timeout-test").then(|| self.key.clone()))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    let tmp = TempDir::new("p2-action-inner-to-and-drip");
    let codex_sock = tmp.path.join("codex-kernel.sock");
    let gem_sock = tmp.path.join("craggemini.sock");

    let codex_hits = Arc::new(AtomicUsize::new(0));
    let codex_chunks = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(AtomicUsize::new(0)); // 0 = slow headers (inner timeout), 1 = dripping body
    let ch = Arc::clone(&codex_hits);
    let cc = Arc::clone(&codex_chunks);
    let cm = Arc::clone(&mode);
    let codex_listener = UnixListener::bind(&codex_sock).unwrap();
    let codex_srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/accounts/{acct}/ops/{op}",
            post(move || {
                let h = Arc::clone(&ch);
                let c = Arc::clone(&cc);
                let m = Arc::clone(&cm);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    if m.load(Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        return axum::response::Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(r#"{"results":[]}"#))
                            .unwrap();
                    }
                    let drip = stream::unfold((), move |_| {
                        let c = Arc::clone(&c);
                        async move {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            c.fetch_add(1, Ordering::SeqCst);
                            Some((Ok::<_, Infallible>(Bytes::from_static(b" ")), ()))
                        }
                    });
                    axum::response::Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from_stream(drip))
                        .unwrap()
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

    let gem_hits = Arc::new(AtomicUsize::new(0));
    let gem_chunks = Arc::new(AtomicUsize::new(0));
    let gh = Arc::clone(&gem_hits);
    let gc = Arc::clone(&gem_chunks);
    let gm = Arc::clone(&mode);
    let gem_listener = UnixListener::bind(&gem_sock).unwrap();
    let gem_srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/infer-admit",
            post(|| async { axum::Json(json!({"allowed":true})) }),
        );
        let app = app.route(
            "/internal/v1/accounts/{acct}/images/{op}",
            post(move || {
                let h = Arc::clone(&gh);
                let c = Arc::clone(&gc);
                let m = Arc::clone(&gm);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    if m.load(Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        return axum::response::Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(r#"{"data":[]}"#))
                            .unwrap();
                    }
                    let drip = stream::unfold((), move |_| {
                        let c = Arc::clone(&c);
                        async move {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            c.fetch_add(1, Ordering::SeqCst);
                            Some((Ok::<_, Infallible>(Bytes::from_static(b" ")), ()))
                        }
                    });
                    axum::response::Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from_stream(drip))
                        .unwrap()
                }
            }),
        );
        while let Ok((stream, _)) = gem_listener.accept().await {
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

    let mut vms = HashMap::new();
    vms.insert(
        "cvm-1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("cvm-1"),
            node_key: CompactString::const_new("codex_vm:cvm-1"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("crag"),
            kernel_socket: Some(codex_sock),
            account_id: Some(CompactString::const_new("acct_1")),
            plan_tier: Some(CompactString::const_new("plus")),
            schedulable: true,
            proxy_ready: true,
            model_denied_until: BTreeMap::new(),
            model_states: BTreeMap::new(),
            ..Default::default()
        }),
    );
    vms.insert(
        "genv-1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("genv-1"),
            node_key: CompactString::const_new("gemini_env:genv-1"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("gemini"),
            kernel_socket: Some(gem_sock.clone()),
            account_id: Some(CompactString::const_new("gacct_1")),
            schedulable: true,
            proxy_ready: true,
            model_denied_until: BTreeMap::new(),
            model_states: BTreeMap::new(),
            ..Default::default()
        }),
    );
    let fleet_concrete = Arc::new(MutFleet {
        vms,
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "first_byte_timeout_ms": 80,
                    "stream_idle_timeout_ms": 5000,
                    "total_retry_deadline_ms": 600
                },
                "gemini": {
                    "failover": {
                        "first_byte_timeout_ms": 80,
                        "stream_idle_timeout_ms": 5000
                    }
                }
            }),
        })),
    });
    let fleet: Arc<dyn FleetSnapshotStore> = fleet_concrete.clone();
    let auth: Arc<dyn AuthStore> = Arc::new(SimpleAuth {
        key: ApiKeyAuthRecord {
            id: CompactString::const_new(MASTER_API_KEY_ID),
            role: CompactString::const_new("master"),
            status: CompactString::const_new("active"),
            ..Default::default()
        },
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-p2-inner-to"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("codex_vm:cvm-1"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm-1"),
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("plus")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-1"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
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
                },
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("codex_vm:cvm-1"),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::const_new("cvm-1"),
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
                        node_key: CompactString::const_new("gemini_env:genv-1"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-1"),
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
        ..Default::default()
    });

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::new(AllowAll),
    ));
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let gemini_client = Arc::new(
        CragGeminiClient::new(
            tmp.path.clone(),
            Arc::clone(&fleet),
            Arc::clone(&api_direct),
        )
        .with_host_socket(gem_sock.clone())
        .with_craggemini_socket(gem_sock),
    );
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            Arc::clone(&fleet),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            api_direct,
        )
        .with_codex_client(codex_client)
        .with_gemini_client(gemini_client),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::All,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    // (a) Tight first_byte_timeout_ms=80 inside larger action_deadline=600ms -> inner transport
    // timeout must map to HTTP 504 (ErrorClass::Timeout), NOT 502!
    let (st_inner, _, _) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-api-key", "sk-p2-timeout-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-5.4","query":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_inner, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(codex_hits.load(Ordering::SeqCst), 1);
    assert_eq!(engine.health().active_leases, 0);

    // (a2) Tight Gemini first_byte_timeout_ms=80 inside larger action_deadline=600ms -> inner
    // transport timeout fires first, maps to HTTP 504 + ErrorClass::Timeout, and releases lease.
    let t_gem_inner = std::time::Instant::now();
    let (st_gem_inner, _, gem_inner_body) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", "sk-p2-timeout-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"gemini-3.1-flash-image","prompt":"slow-header"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_gem_inner, StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_gem_inner.elapsed() < Duration::from_millis(350),
        "expected inner first_byte_timeout_ms=80 to fire before 400ms mock / 600ms deadline, got {:?}",
        t_gem_inner.elapsed()
    );
    assert_eq!(gem_hits.load(Ordering::SeqCst), 1);
    let gem_inner_msg = gem_inner_body.to_string().to_ascii_lowercase();
    assert!(
        gem_inner_msg.contains("timeout") || gem_inner_msg.contains("timed out"),
        "expected inner transport timeout message, got: {gem_inner_body}"
    );
    assert!(
        !gem_inner_msg.contains("retry deadline exceeded"),
        "expected inner timeout rather than outer deadline: {gem_inner_body}"
    );
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(engine.node_health_snapshot("gemini_env:genv-1").3, 1);

    // (b) Switch to dripping body mode + tight total_retry_deadline_ms=120 for Codex & Gemini Actions
    mode.store(1, Ordering::SeqCst);
    *fleet_concrete.routing.write() = Arc::new(RoutingSnapshot {
        version: 2,
        loaded_at_ms: 2,
        raw: json!({
            "failover": {
                "max_account_switches": 0,
                "first_byte_timeout_ms": 5000,
                "stream_idle_timeout_ms": 5000,
                "total_retry_deadline_ms": 120
            },
            "gemini": {
                "failover": {
                    "first_byte_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 5000
                }
            }
        }),
    });
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("codex_vm:cvm-1"),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("gemini_env:genv-1"),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });

    let t_codex = std::time::Instant::now();
    let (st_codex_drip, _, _) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-api-key", "sk-p2-timeout-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-5.4","query":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_codex_drip, StatusCode::GATEWAY_TIMEOUT);
    assert!(t_codex.elapsed() < Duration::from_secs(1));
    assert_eq!(codex_hits.load(Ordering::SeqCst), 2);
    assert!(
        codex_chunks.load(Ordering::SeqCst) >= 2,
        "expected >=2 dripped chunks for Codex Action"
    );

    let t_gem = std::time::Instant::now();
    let (st_gem_drip, _, _) = resp_json_and_status(
        app.oneshot(
            Request::post("/v1/images/generations")
                .header("x-api-key", "sk-p2-timeout-test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"gemini-3.1-flash-image","prompt":"drip"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st_gem_drip, StatusCode::GATEWAY_TIMEOUT);
    assert!(t_gem.elapsed() < Duration::from_secs(1));
    assert_eq!(gem_hits.load(Ordering::SeqCst), 2);
    assert!(
        gem_chunks.load(Ordering::SeqCst) >= 2,
        "expected >=2 dripped chunks for Gemini Images Action"
    );
    assert_eq!(engine.health().active_leases, 0);

    codex_srv.abort();
    gem_srv.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn p2_alpha_search_slow_billing_releases_permit_tracks_inflight_and_stages_overlay() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CodexUdsClient, CragUdsClient,
        FailoverRunner, PriceCatalog,
    };
    use parking_lot::RwLock;
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use tokio::net::UnixListener;

    struct AllowAll;
    impl CragLicenseVerifier for AllowAll {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct Fleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for Fleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing.read())
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    struct SlowActionAuth {
        keys: Mutex<HashMap<String, ApiKeyAuthRecord>>,
        overlay_req_used: Mutex<HashMap<String, i64>>,
        persisted_req_used: Mutex<HashMap<String, i64>>,
        active_conc: Arc<AtomicUsize>,
        billing_done: Arc<AtomicUsize>,
        billing_entered_count: Arc<AtomicUsize>,
        billing_entered: Arc<tokio::sync::Notify>,
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl AuthStore for SlowActionAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            let Some(mut rec) = self.keys.lock().unwrap().get(raw_key).cloned() else {
                return Ok(None);
            };
            let persisted = *self
                .persisted_req_used
                .lock()
                .unwrap()
                .get(rec.id.as_str())
                .unwrap_or(&0);
            let overlay = *self
                .overlay_req_used
                .lock()
                .unwrap()
                .get(rec.id.as_str())
                .unwrap_or(&0);
            rec.quota_requests_used = rec.effective_quota_requests_used() + persisted + overlay;
            let limit = rec.effective_quota_requests();
            if limit > 0 && rec.quota_requests_used >= limit {
                rec.status = CompactString::const_new("quota_exhausted");
            }
            Ok(Some(rec))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let cur = self.active_conc.load(Ordering::SeqCst);
            if max > 0 && cur >= max as usize {
                return Err(StoreError::ConcurrencyLimitExceeded {
                    key_id: key_id.to_owned(),
                    max,
                });
            }
            self.active_conc.fetch_add(1, Ordering::SeqCst);
            let active_drop = Arc::clone(&self.active_conc);
            Ok(ConcurrencyPermit::new(
                key_id,
                "slot-action",
                Some(Box::new(move || {
                    active_drop.fetch_sub(1, Ordering::SeqCst);
                })),
            ))
        }
        fn stage_billing_overlay(&self, delta: &BillingDelta) -> bool {
            let mut map = self.overlay_req_used.lock().unwrap();
            *map.entry(delta.api_key_id.to_string()).or_insert(0) += delta.requests as i64;
            true
        }
        async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
            let staged = self.stage_billing_overlay(&delta);
            self.record_billing_delta_with_stage(delta, staged).await
        }
        async fn record_billing_delta_with_stage(
            &self,
            delta: BillingDelta,
            already_staged: bool,
        ) -> Result<(), StoreError> {
            if !already_staged {
                let _ = self.stage_billing_overlay(&delta);
            }
            self.billing_entered_count.fetch_add(1, Ordering::SeqCst);
            self.billing_entered.notify_waiters();
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            {
                let mut persisted = self.persisted_req_used.lock().unwrap();
                *persisted.entry(delta.api_key_id.to_string()).or_insert(0) +=
                    delta.requests as i64;
            }
            {
                let mut overlay = self.overlay_req_used.lock().unwrap();
                let entry = overlay.entry(delta.api_key_id.to_string()).or_insert(0);
                *entry = (*entry - delta.requests as i64).max(0);
            }
            self.billing_done.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    let tmp = TempDir::new("p2-action-slow-billing");
    let codex_sock = tmp.path.join("codex-kernel.sock");
    let hits = Arc::new(AtomicUsize::new(0));
    let upstream_delay_ms = Arc::new(AtomicUsize::new(0));
    let h_srv = Arc::clone(&hits);
    let delay_srv = Arc::clone(&upstream_delay_ms);
    let listener = UnixListener::bind(&codex_sock).unwrap();
    let srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/accounts/{acct}/ops/{op}",
            post(move || {
                let h = Arc::clone(&h_srv);
                let d = Arc::clone(&delay_srv);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    let ms = d.load(Ordering::SeqCst);
                    if ms > 0 {
                        tokio::time::sleep(Duration::from_millis(ms as u64)).await;
                    }
                    axum::response::Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"results":[]}"#))
                        .unwrap()
                }
            }),
        );
        while let Ok((stream, _)) = listener.accept().await {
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

    let mut vms = HashMap::new();
    vms.insert(
        "cvm-1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("cvm-1"),
            node_key: CompactString::const_new("codex_vm:cvm-1"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("crag"),
            kernel_socket: Some(codex_sock),
            account_id: Some(CompactString::const_new("acct_1")),
            plan_tier: Some(CompactString::const_new("plus")),
            schedulable: true,
            proxy_ready: true,
            model_denied_until: BTreeMap::new(),
            model_states: BTreeMap::new(),
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(Fleet {
        vms,
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "first_byte_timeout_ms": 2000,
                    "stream_idle_timeout_ms": 2000,
                    "total_retry_deadline_ms": 5000
                }
            }),
        })),
    });

    let active_conc = Arc::new(AtomicUsize::new(0));
    let billing_done = Arc::new(AtomicUsize::new(0));
    let billing_entered_count = Arc::new(AtomicUsize::new(0));
    let billing_entered = Arc::new(tokio::sync::Notify::new());
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());

    let mut keys = HashMap::new();
    keys.insert(
        "sk-action-slow".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_action_slow"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            max_concurrency: Some(1),
            quota_requests: 10,
            ..Default::default()
        },
    );
    keys.insert(
        "sk-action-capped".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_action_capped"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            max_concurrency: Some(1),
            quota_requests: 1,
            quota_requests_used: 0,
            ..Default::default()
        },
    );
    keys.insert(
        "sk-action-waiter-cap".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_action_waiter_cap"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            max_concurrency: Some(1),
            quota_requests: 1,
            quota_requests_used: 0,
            ..Default::default()
        },
    );
    let auth: Arc<dyn AuthStore> = Arc::new(SlowActionAuth {
        keys: Mutex::new(keys),
        overlay_req_used: Mutex::new(HashMap::new()),
        persisted_req_used: Mutex::new(HashMap::new()),
        active_conc: Arc::clone(&active_conc),
        billing_done: Arc::clone(&billing_done),
        billing_entered_count: Arc::clone(&billing_entered_count),
        billing_entered: Arc::clone(&billing_entered),
        gate_open: Arc::clone(&gate_open),
        gate_notify: Arc::clone(&gate_notify),
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-action-slow"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("codex_vm:cvm-1"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("cvm-1"),
                provider: Provider::Openai,
                protocol: None,
                owner_id: None,
                plan_tier: Some(CompactString::const_new("plus")),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("codex_vm:cvm-1"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm-1"),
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
        ..Default::default()
    });

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::new(AllowAll),
    ));
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            Arc::clone(&fleet),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            api_direct,
        )
        .with_codex_client(codex_client),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::All,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    // 1. Slow billing on `POST /v1/alpha/search` drops concurrency permit immediately,
    //    returns HTTP 200 within the bounded (~500ms) pre-commit wait, and keeps InflightGuard active.
    let app1 = app.clone();
    let t0 = std::time::Instant::now();
    let req1 = tokio::spawn(async move {
        app1.oneshot(
            Request::post("/v1/alpha/search")
                .header("x-api-key", "sk-action-slow")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gpt-5.4","query":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap()
    });
    while billing_entered_count.load(Ordering::SeqCst) < 1 {
        let notified = billing_entered.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if billing_entered_count.load(Ordering::SeqCst) >= 1 {
            break;
        }
        notified.await;
    }
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    let resp1 = req1.await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert!(
        t0.elapsed() < Duration::from_millis(900),
        "expected bounded pre-commit wait on /v1/alpha/search, elapsed={:?}",
        t0.elapsed()
    );
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 0);
    assert_eq!(handover.in_flight_count(), 1);

    let mut drain_fut = Box::pin(handover.wait_inflight_drain(Duration::from_secs(2)));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut drain_fut)
            .await
            .is_err(),
        "wait_inflight_drain must block while detached Action billing task is still running"
    );

    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(drain_fut.await);
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 1);

    // 2. With gate closed again, synchronous staging ensures `quota_requests=1` blocks a follow-up request.
    gate_open.store(false, Ordering::SeqCst);
    let hits_before = hits.load(Ordering::SeqCst);
    let cap1 = app
        .clone()
        .oneshot(
            Request::post("/v1/alpha/search")
                .header("x-api-key", "sk-action-capped")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gpt-5.4","query":"cap-1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap1.status(), StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), hits_before + 1);
    assert_eq!(billing_done.load(Ordering::SeqCst), 1);

    let cap2 = app
        .clone()
        .oneshot(
            Request::post("/v1/alpha/search")
                .header("x-api-key", "sk-action-capped")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gpt-5.4","query":"cap-2"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), hits_before + 1);

    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(handover.wait_inflight_drain(Duration::from_secs(2)).await);
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 2);

    // 3. Concurrent waiter at quota boundary (`max_concurrency=1`, `quota_requests=1`):
    //    Req B waits in concurrency loop while Req A is in flight; Req A stages quota BEFORE dropping
    //    its permit, so Req B wakes up, rechecks quota, and returns 429 without hitting upstream.
    gate_open.store(false, Ordering::SeqCst);
    upstream_delay_ms.store(120, Ordering::SeqCst);
    let hits_before_waiter = hits.load(Ordering::SeqCst);
    let app_w1 = app.clone();
    let req_w1 = tokio::spawn(async move {
        app_w1
            .oneshot(
                Request::post("/v1/alpha/search")
                    .header("x-api-key", "sk-action-waiter-cap")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-5.4","query":"w1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap()
    });
    while active_conc.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    let req_w2 = tokio::spawn(async move {
        app.oneshot(
            Request::post("/v1/alpha/search")
                .header("x-api-key", "sk-action-waiter-cap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gpt-5.4","query":"w2"}"#))
                .unwrap(),
        )
        .await
        .unwrap()
    });
    let (resp_w1, resp_w2) = tokio::join!(req_w1, req_w2);
    assert_eq!(resp_w1.unwrap().status(), StatusCode::OK);
    assert_eq!(resp_w2.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), hits_before_waiter + 1);

    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(handover.wait_inflight_drain(Duration::from_secs(2)).await);
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 3);

    srv.abort();
}

#[tokio::test]
async fn unified_messages_pre_commit_deadline_bounds_slow_ingress_and_shares_budget() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerifier, NoopPreDispatchGate, PreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::RwLock;
    use std::sync::atomic::{AtomicU32, AtomicU64};
    use std::time::Instant;

    struct ConfigurableUnifiedAuth {
        auth_delay_ms: AtomicU64,
        conc_delay_ms: AtomicU64,
        rpm_limit: AtomicU32,
        rollback_rpm_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AuthStore for ConfigurableUnifiedAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            let ms = self.auth_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            if raw_key == "sk-unified-ingress-dl" {
                Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_unified_dl"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    rpm: self.rpm_limit.load(Ordering::SeqCst),
                    max_concurrency: Some(4),
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }

        async fn check_and_incr_rpm(
            &self,
            _key_id: &str,
            limit: u32,
            now_ms: u64,
        ) -> Result<gateway_store::RpmCheckResult, StoreError> {
            let reset_at_ms = now_ms + 60_000;
            Ok(gateway_store::RpmCheckResult {
                allowed: true,
                current: 1,
                limit,
                retry_after_sec: 0,
                reset_at_ms,
                reservation: Some(gateway_store::RpmReservation {
                    backend: gateway_store::RpmChargeBackend::Local,
                    bucket: (now_ms / 1_000) / 60,
                    reset_at_ms,
                }),
            })
        }

        async fn rollback_rpm(&self, _key_id: &str, _reset_at_ms: u64) {
            self.rollback_rpm_calls.fetch_add(1, Ordering::SeqCst);
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let ms = self.conc_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            Ok(ConcurrencyPermit::new(key_id, "slot-unified-dl", None))
        }

        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct StubFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            self.routing.read().unwrap().clone()
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StubLicense;
    impl CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &Path,
            _: &VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("unified-ingress-dl");
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_delay_ms = Arc::new(AtomicU64::new(0));
    let up_hits_srv = Arc::clone(&upstream_hits);
    let up_delay_srv = Arc::clone(&upstream_delay_ms);
    let mock_upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let hits = Arc::clone(&up_hits_srv);
            let delay = Arc::clone(&up_delay_srv);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let ms = delay.load(Ordering::SeqCst);
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"id":"msg_dl_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}}"#,
                    ))
                    .unwrap()
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_srv = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let mut vms = HashMap::new();
    vms.insert(
        "vm-dl".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-dl"),
            node_key: CompactString::const_new("claude_vm:vm-dl"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("http_mock"),
            proxy_url: Some(format!("http://{up_addr}")),
            account_id: Some(CompactString::const_new("acct-dl")),
            schedulable: true,
            proxy_ready: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet {
        vms,
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "total_retry_deadline_ms": 150
                }
            }),
        })),
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-unified-dl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-dl"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-dl"),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm-dl"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-dl"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    member_order: 1,
                    prompt_mask_override: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let rollback_rpm_calls = Arc::new(AtomicUsize::new(0));
    let auth_concrete = Arc::new(ConfigurableUnifiedAuth {
        auth_delay_ms: AtomicU64::new(0),
        conc_delay_ms: AtomicU64::new(0),
        rpm_limit: AtomicU32::new(0),
        rollback_rpm_calls: Arc::clone(&rollback_rpm_calls),
    });
    let auth_store: Arc<dyn AuthStore> = auth_concrete.clone();
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let api_direct = Arc::new(ApiDirectClient::new(Duration::from_secs(5)));
    let crag_client = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        fleet.clone(),
        Arc::new(StubLicense),
    ));
    let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(NoopPreDispatchGate);
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth_store),
        fleet.clone(),
        Arc::clone(&log_sink),
        Arc::clone(&pre_dispatch),
        Arc::clone(&crag_client),
        api_direct,
    ));
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store,
        fleet_store: fleet,
        pre_dispatch,
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    let msg_body = || {
        Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#,
        )
    };

    // Subcase A: Slow body upload (>150ms) returns 504 with zero upstream dispatches.
    let slow_body = Body::from_stream(stream::once(async move {
        tokio::time::sleep(Duration::from_millis(450)).await;
        Ok::<Bytes, Infallible>(msg_body())
    }));
    let t_body = Instant::now();
    let resp_body = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-ingress-dl")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(slow_body)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_body.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_body.elapsed() < Duration::from_millis(350),
        "slow body exceeded pre-commit deadline: {:?}",
        t_body.elapsed()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Subcase B: Slow auth lookup (>150ms) returns 504 with zero upstream dispatches.
    auth_concrete.auth_delay_ms.store(450, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(0, Ordering::SeqCst);
    let t_auth = Instant::now();
    let resp_auth = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-ingress-dl")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(msg_body()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_auth.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_auth.elapsed() < Duration::from_millis(350),
        "slow auth exceeded pre-commit deadline: {:?}",
        t_auth.elapsed()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Subcase C: Slow concurrency permit + detached RPM rollback returns 504 immediately and rolls back RPM.
    auth_concrete.auth_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(450, Ordering::SeqCst);
    auth_concrete.rpm_limit.store(100, Ordering::SeqCst);
    let t_conc = Instant::now();
    let resp_conc = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-ingress-dl")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(msg_body()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_conc.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_conc.elapsed() < Duration::from_millis(350),
        "slow conc exceeded pre-commit deadline: {:?}",
        t_conc.elapsed()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert!(handover.wait_inflight_drain(Duration::from_secs(2)).await);
    assert_eq!(rollback_rpm_calls.load(Ordering::SeqCst), 1);

    // Subcase D: Fast ingress leaves enough shared budget for 80ms upstream (within 150ms) -> 200 OK.
    auth_concrete.auth_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.rpm_limit.store(0, Ordering::SeqCst);
    upstream_delay_ms.store(80, Ordering::SeqCst);
    let hits_before_ok = upstream_hits.load(Ordering::SeqCst);
    let resp_ok = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-ingress-dl")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(msg_body()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), hits_before_ok + 1);
    assert_eq!(engine.health().active_leases, 0);

    // Subcase E: Shared budget across ingress + upstream: 90ms auth + 120ms upstream = 210ms > 150ms -> 502/504!
    auth_concrete.auth_delay_ms.store(90, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(0, Ordering::SeqCst);
    upstream_delay_ms.store(120, Ordering::SeqCst);
    let t_shared = Instant::now();
    let resp_shared = app
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-ingress-dl")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(msg_body()))
                .unwrap(),
        )
        .await
        .unwrap();
    let resp_shared_status = resp_shared.status();
    let resp_shared_body =
        String::from_utf8_lossy(&resp_shared.into_body().collect().await.unwrap().to_bytes())
            .into_owned();
    assert!(
        matches!(
            resp_shared_status,
            StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT
        ),
        "expected 502/504 timeout on shared budget, got {resp_shared_status}: {resp_shared_body}"
    );
    let resp_shared_lower = resp_shared_body.to_ascii_lowercase();
    assert!(
        resp_shared_lower.contains("deadline") || resp_shared_lower.contains("timeout"),
        "expected deadline/timeout wording, got: {resp_shared_body}"
    );
    assert!(
        t_shared.elapsed() < Duration::from_millis(300),
        "runner failed to inherit ingress deadline: {:?}",
        t_shared.elapsed()
    );
    assert_eq!(engine.health().active_leases, 0);

    up_srv.abort();
}

#[tokio::test]
async fn unified_native_anthropic_nonstream_stalled_billing_stages_overlay_and_respects_deadline() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerifier, NoopPreDispatchGate, PreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Mutex, RwLock};
    use std::time::Instant;

    struct StubFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            self.routing.read().unwrap().clone()
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StubLicense;
    impl CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &Path,
            _: &VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("unified-native-stalled-billing");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let mock_upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let hits = Arc::clone(&hits_srv);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"id":"msg_native_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"native-ok"}],"stop_reason":"end_turn","usage":{"input_tokens":12,"output_tokens":7}}"#,
                    ))
                    .unwrap()
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_srv = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let mut vms = HashMap::new();
    vms.insert(
        "vm-nb".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-nb"),
            node_key: CompactString::const_new("claude_vm:vm-nb"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("http_mock"),
            proxy_url: Some(format!("http://{up_addr}")),
            account_id: Some(CompactString::const_new("acct-nb")),
            schedulable: true,
            proxy_ready: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet {
        vms,
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "total_retry_deadline_ms": 150
                }
            }),
        })),
    });

    let active_conc = Arc::new(AtomicUsize::new(0));
    let billing_done = Arc::new(AtomicUsize::new(0));
    let billing_entered_count = Arc::new(AtomicUsize::new(0));
    let billing_entered = Arc::new(tokio::sync::Notify::new());
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());
    let mut keys = HashMap::new();
    keys.insert(
        "sk-unified-capped".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_unified_capped"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            quota_requests: 1,
            max_concurrency: Some(1),
            ..Default::default()
        },
    );

    struct StalledNativeBillingAuth {
        keys: Mutex<HashMap<String, ApiKeyAuthRecord>>,
        overlay_req_used: Mutex<HashMap<String, i64>>,
        persisted_req_used: Mutex<HashMap<String, i64>>,
        active_conc: Arc<AtomicUsize>,
        billing_done: Arc<AtomicUsize>,
        billing_entered_count: Arc<AtomicUsize>,
        billing_entered: Arc<tokio::sync::Notify>,
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl AuthStore for StalledNativeBillingAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            let Some(mut rec) = self.keys.lock().unwrap().get(raw_key).cloned() else {
                return Ok(None);
            };
            let persisted = *self
                .persisted_req_used
                .lock()
                .unwrap()
                .get(rec.id.as_str())
                .unwrap_or(&0);
            let overlay = *self
                .overlay_req_used
                .lock()
                .unwrap()
                .get(rec.id.as_str())
                .unwrap_or(&0);
            rec.quota_requests_used = rec.effective_quota_requests_used() + persisted + overlay;
            let limit = rec.effective_quota_requests();
            if limit > 0 && rec.quota_requests_used >= limit {
                rec.status = CompactString::const_new("quota_exhausted");
            }
            Ok(Some(rec))
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let cur = self.active_conc.load(Ordering::SeqCst);
            if max > 0 && cur >= max as usize {
                return Err(StoreError::ConcurrencyLimitExceeded {
                    key_id: key_id.to_owned(),
                    max,
                });
            }
            self.active_conc.fetch_add(1, Ordering::SeqCst);
            let active_drop = Arc::clone(&self.active_conc);
            Ok(ConcurrencyPermit::new(
                key_id,
                "slot-native-billing",
                Some(Box::new(move || {
                    active_drop.fetch_sub(1, Ordering::SeqCst);
                })),
            ))
        }

        fn stage_billing_overlay(&self, delta: &BillingDelta) -> bool {
            let mut map = self.overlay_req_used.lock().unwrap();
            *map.entry(delta.api_key_id.to_string()).or_insert(0) += delta.requests as i64;
            true
        }

        async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
            let staged = self.stage_billing_overlay(&delta);
            self.record_billing_delta_with_stage(delta, staged).await
        }

        async fn record_billing_delta_with_stage(
            &self,
            delta: BillingDelta,
            already_staged: bool,
        ) -> Result<(), StoreError> {
            if !already_staged {
                let _ = self.stage_billing_overlay(&delta);
            }
            self.billing_entered_count.fetch_add(1, Ordering::SeqCst);
            self.billing_entered.notify_waiters();
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            {
                let mut persisted = self.persisted_req_used.lock().unwrap();
                *persisted.entry(delta.api_key_id.to_string()).or_insert(0) +=
                    delta.requests as i64;
            }
            {
                let mut overlay = self.overlay_req_used.lock().unwrap();
                let entry = overlay.entry(delta.api_key_id.to_string()).or_insert(0);
                *entry = (*entry - delta.requests as i64).max(0);
            }
            self.billing_done.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let auth: Arc<dyn AuthStore> = Arc::new(StalledNativeBillingAuth {
        keys: Mutex::new(keys),
        overlay_req_used: Mutex::new(HashMap::new()),
        persisted_req_used: Mutex::new(HashMap::new()),
        active_conc: Arc::clone(&active_conc),
        billing_done: Arc::clone(&billing_done),
        billing_entered_count: Arc::clone(&billing_entered_count),
        billing_entered: Arc::clone(&billing_entered),
        gate_open: Arc::clone(&gate_open),
        gate_notify: Arc::clone(&gate_notify),
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-unified-nb"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-nb"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-nb"),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm-nb"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-nb"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    member_order: 1,
                    prompt_mask_override: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let api_direct = Arc::new(ApiDirectClient::new(Duration::from_secs(5)));
    let crag_client = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        fleet.clone(),
        Arc::new(StubLicense),
    ));
    let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(NoopPreDispatchGate);
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth),
        fleet.clone(),
        Arc::clone(&log_sink),
        Arc::clone(&pre_dispatch),
        Arc::clone(&crag_client),
        api_direct,
    ));
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch,
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    let req1 = Request::post("/v1/messages")
        .header("x-api-key", "sk-unified-capped")
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"nb-1"}]}"#,
        ))
        .unwrap();
    let t0 = Instant::now();
    let resp1 = app.clone().oneshot(req1).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert!(
        t0.elapsed() < Duration::from_millis(350),
        "native Anthropic non-stream response stalled on billing flush: {:?}",
        t0.elapsed()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 0);
    assert_eq!(handover.in_flight_count(), 1);

    let mut drain_fut = Box::pin(handover.wait_inflight_drain(Duration::from_secs(2)));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut drain_fut)
            .await
            .is_err(),
        "wait_inflight_drain must wait while detached unified billing task is still stalled"
    );

    // Follow-up request while billing gate is STILL closed sees staged overlay and rejects with 429!
    let resp2 = app
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-capped")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"nb-2"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(drain_fut.await);
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 1);

    up_srv.abort();
}

#[tokio::test(start_paused = true)]
async fn unified_unauth_and_non_master_pin_header_capped_at_55s_while_master_gets_configured_deadline()
 {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerifier, NoopPreDispatchGate, PreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::RwLock;
    use std::sync::atomic::AtomicU64;

    struct ConfigurablePinAuth {
        auth_delay_ms: AtomicU64,
        conc_delay_ms: AtomicU64,
    }

    #[async_trait]
    impl AuthStore for ConfigurablePinAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            let ms = self.auth_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            match raw_key {
                "sk-non-master-pin" => Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_non_master_pin"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    max_concurrency: Some(4),
                    ..Default::default()
                })),
                "sk-master-pin" => Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new(gateway_store::MASTER_API_KEY_ID),
                    role: CompactString::const_new("master"),
                    status: CompactString::const_new("active"),
                    max_concurrency: Some(4),
                    ..Default::default()
                })),
                _ => Ok(None),
            }
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let ms = self.conc_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            Ok(ConcurrencyPermit::new(key_id, "slot-pin-dl", None))
        }

        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct StubFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            self.routing.read().unwrap().clone()
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StubLicense;
    impl CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &Path,
            _: &VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("pin-deadline-cap");
    let mut vms = HashMap::new();
    vms.insert(
        "vm-diag".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-diag"),
            node_key: CompactString::const_new("claude_vm:vm-diag"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("http_mock"),
            proxy_url: Some("http://127.0.0.1:1".to_owned()),
            schedulable: true,
            proxy_ready: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet {
        vms,
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "total_retry_deadline_ms": 90_000
                }
            }),
        })),
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-pin-dl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            ..Default::default()
        },
        ..Default::default()
    });

    let auth_concrete = Arc::new(ConfigurablePinAuth {
        auth_delay_ms: AtomicU64::new(0),
        conc_delay_ms: AtomicU64::new(0),
    });
    let auth_store: Arc<dyn AuthStore> = auth_concrete.clone();
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let crag_client = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        fleet.clone(),
        Arc::new(StubLicense),
    ));
    let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(NoopPreDispatchGate);
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth_store),
        fleet.clone(),
        Arc::clone(&log_sink),
        Arc::clone(&pre_dispatch),
        Arc::clone(&crag_client),
        Arc::new(ApiDirectClient::new(Duration::from_secs(5))),
    ));
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store,
        fleet_store: fleet,
        pre_dispatch,
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    let msg_bytes = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"pin"}]}"#,
    );

    // Subcase A: Unauthenticated request with forged pin header must still cap body read at 55s, NOT 90s.
    let slow_body = Body::from_stream(stream::once(async move {
        tokio::time::sleep(Duration::from_secs(120)).await;
        Ok::<Bytes, Infallible>(Bytes::new())
    }));
    let t_body = tokio::time::Instant::now();
    let resp_body = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-kin-vm", "vm-diag")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(slow_body)
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed_body = t_body.elapsed();
    assert_eq!(resp_body.status(), StatusCode::GATEWAY_TIMEOUT);
    let body_text_a =
        String::from_utf8_lossy(&resp_body.into_body().collect().await.unwrap().to_bytes())
            .into_owned();
    assert!(
        elapsed_body >= Duration::from_secs(55) && elapsed_body < Duration::from_secs(60),
        "expected 55s ordinary cap on unauthenticated body read, got {elapsed_body:?}: {body_text_a}"
    );
    assert!(body_text_a.contains("55000ms"), "{body_text_a}");

    // Subcase A2: Non-master slow body with forged pin header must still cap at 55s, NOT 90s.
    let slow_body_nm = Body::from_stream(stream::once(async move {
        tokio::time::sleep(Duration::from_secs(120)).await;
        Ok::<Bytes, Infallible>(Bytes::new())
    }));
    let t_body_nm = tokio::time::Instant::now();
    let resp_body_nm = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-non-master-pin")
                .header("x-kin-vm", "vm-diag")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(slow_body_nm)
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed_body_nm = t_body_nm.elapsed();
    assert_eq!(resp_body_nm.status(), StatusCode::GATEWAY_TIMEOUT);
    let body_text_a2 =
        String::from_utf8_lossy(&resp_body_nm.into_body().collect().await.unwrap().to_bytes())
            .into_owned();
    assert!(
        elapsed_body_nm >= Duration::from_secs(55) && elapsed_body_nm < Duration::from_secs(60),
        "expected 55s ordinary cap on non-master body read, got {elapsed_body_nm:?}: {body_text_a2}"
    );
    assert!(body_text_a2.contains("55000ms"), "{body_text_a2}");

    // Subcase A3: Verified master key with pin header preserves full 90s budget across slow body read.
    let slow_body_master = Body::from_stream(stream::once(async move {
        tokio::time::sleep(Duration::from_secs(120)).await;
        Ok::<Bytes, Infallible>(Bytes::new())
    }));
    let t_body_master = tokio::time::Instant::now();
    let resp_body_master = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-master-pin")
                .header("x-kin-vm", "vm-diag")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(slow_body_master)
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed_body_master = t_body_master.elapsed();
    assert_eq!(resp_body_master.status(), StatusCode::GATEWAY_TIMEOUT);
    let body_text_a3 = String::from_utf8_lossy(
        &resp_body_master
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .into_owned();
    assert!(
        elapsed_body_master >= Duration::from_secs(90),
        "expected 90s diagnostics deadline across master slow body read, got {elapsed_body_master:?}: {body_text_a3}"
    );
    assert!(body_text_a3.contains("90000ms"), "{body_text_a3}");

    // Subcase B: Stalled auth with forged pin header must also cap at 55s, NOT 90s.
    auth_concrete.auth_delay_ms.store(120_000, Ordering::SeqCst);
    let t_auth = tokio::time::Instant::now();
    let resp_auth = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-non-master-pin")
                .header("x-kin-vm", "vm-diag")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(msg_bytes.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed_auth = t_auth.elapsed();
    assert_eq!(resp_auth.status(), StatusCode::GATEWAY_TIMEOUT);
    let body_text_b =
        String::from_utf8_lossy(&resp_auth.into_body().collect().await.unwrap().to_bytes())
            .into_owned();
    assert!(
        elapsed_auth >= Duration::from_secs(55) && elapsed_auth < Duration::from_secs(60),
        "expected 55s ordinary cap on pre-auth lookup, got {elapsed_auth:?}: {body_text_b}"
    );
    assert!(body_text_b.contains("55000ms"), "{body_text_b}");

    // Subcase C: Authenticated non-master key with forged pin header caps post-auth concurrency wait at 55s.
    auth_concrete.auth_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(120_000, Ordering::SeqCst);
    let t_non_master = tokio::time::Instant::now();
    let resp_non_master = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-non-master-pin")
                .header("x-kin-vm", "vm-diag")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(msg_bytes.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed_non_master = t_non_master.elapsed();
    assert_eq!(resp_non_master.status(), StatusCode::GATEWAY_TIMEOUT);
    let body_text_c = String::from_utf8_lossy(
        &resp_non_master
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .into_owned();
    assert!(
        elapsed_non_master >= Duration::from_secs(55)
            && elapsed_non_master < Duration::from_secs(60),
        "expected 55s cap for non-master key with pin header, got {elapsed_non_master:?}: {body_text_c}"
    );
    assert!(body_text_c.contains("55000ms"), "{body_text_c}");

    // Subcase D: Authenticated master key with pin header receives configured 90s deadline.
    let t_master = tokio::time::Instant::now();
    let resp_master = app
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-master-pin")
                .header("x-kin-vm", "vm-diag")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(msg_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed_master = t_master.elapsed();
    assert_eq!(resp_master.status(), StatusCode::GATEWAY_TIMEOUT);
    let body_text_d =
        String::from_utf8_lossy(&resp_master.into_body().collect().await.unwrap().to_bytes())
            .into_owned();
    assert!(
        elapsed_master >= Duration::from_secs(90),
        "expected configured 90s diagnostics deadline for master key, got {elapsed_master:?}: {body_text_d}"
    );
    assert!(body_text_d.contains("90000ms"), "{body_text_d}");
}

#[tokio::test]
async fn unified_auth_rpm_timeout_rolls_back_late_commit_and_holds_handover_drain() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerifier, NoopPreDispatchGate, PreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::path::Path;
    use std::sync::RwLock;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    struct StalledRpmAuth {
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
        rpm_entered: Arc<tokio::sync::Notify>,
        rpm_committed: Arc<AtomicUsize>,
        rollback_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AuthStore for StalledRpmAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            if raw_key == "sk-rpm-timeout" {
                Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_rpm_timeout"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    rpm: 10,
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }

        async fn check_and_incr_rpm(
            &self,
            _key_id: &str,
            limit: u32,
            _now_ms: u64,
        ) -> Result<gateway_store::RpmCheckResult, StoreError> {
            self.rpm_entered.notify_waiters();
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            self.rpm_committed.fetch_add(1, Ordering::SeqCst);
            Ok(gateway_store::RpmCheckResult {
                allowed: true,
                current: 1,
                limit,
                retry_after_sec: 0,
                reset_at_ms: 1_800_000_060_000,
                reservation: Some(gateway_store::RpmReservation {
                    backend: gateway_store::RpmChargeBackend::Local,
                    bucket: 30_000_000,
                    reset_at_ms: 1_800_000_060_000,
                }),
            })
        }

        async fn rollback_rpm(&self, key_id: &str, reset_at_ms: u64) {
            if key_id == "ak_rpm_timeout" && reset_at_ms == 1_800_000_060_000 {
                self.rollback_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn rollback_rpm_reservation(
            &self,
            key_id: &str,
            reservation: gateway_store::RpmReservation,
        ) {
            if key_id == "ak_rpm_timeout"
                && reservation.backend == gateway_store::RpmChargeBackend::Local
                && reservation.bucket == 30_000_000
                && reservation.reset_at_ms == 1_800_000_060_000
            {
                self.rollback_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-rpm-to", None))
        }

        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct StubFleet {
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            self.routing.read().unwrap().clone()
        }
        fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StubLicense;
    impl CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &Path,
            _: &VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("rpm-timeout-rollback");
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet {
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "total_retry_deadline_ms": 120
                }
            }),
        })),
    });
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());
    let rpm_entered = Arc::new(tokio::sync::Notify::new());
    let rpm_committed = Arc::new(AtomicUsize::new(0));
    let rollback_calls = Arc::new(AtomicUsize::new(0));
    let auth: Arc<dyn AuthStore> = Arc::new(StalledRpmAuth {
        gate_open: Arc::clone(&gate_open),
        gate_notify: Arc::clone(&gate_notify),
        rpm_entered: Arc::clone(&rpm_entered),
        rpm_committed: Arc::clone(&rpm_committed),
        rollback_calls: Arc::clone(&rollback_calls),
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let crag_client = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        fleet.clone(),
        Arc::new(StubLicense),
    ));
    let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(NoopPreDispatchGate);
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth),
        fleet.clone(),
        Arc::clone(&log_sink),
        Arc::clone(&pre_dispatch),
        Arc::clone(&crag_client),
        Arc::new(ApiDirectClient::new(Duration::from_secs(5))),
    ));
    let dp = GatewayDataPlane {
        engine,
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch,
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    let t0 = Instant::now();
    let resp = app
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-rpm-timeout")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"rpm-rb"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t0.elapsed() < Duration::from_millis(400),
        "auth RPM timeout exceeded pre-commit deadline: {:?}",
        t0.elapsed()
    );
    assert_eq!(rpm_committed.load(Ordering::SeqCst), 0);
    assert_eq!(rollback_calls.load(Ordering::SeqCst), 0);
    assert_eq!(handover.in_flight_count(), 1);

    let mut drain_fut = Box::pin(handover.wait_inflight_drain(Duration::from_secs(2)));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut drain_fut)
            .await
            .is_err(),
        "wait_inflight_drain must wait while late-RPM rollback task is active"
    );

    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(drain_fut.await);
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(rpm_committed.load(Ordering::SeqCst), 1);
    assert_eq!(rollback_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unified_auth_rpm_handler_drop_rolls_back_late_commit_and_holds_handover_drain() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerifier, NoopPreDispatchGate, PreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::path::Path;
    use std::sync::RwLock;
    use std::sync::atomic::AtomicBool;

    struct CancelRpmAuth {
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
        rpm_entered: Arc<tokio::sync::Notify>,
        rpm_committed: Arc<AtomicUsize>,
        rollback_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AuthStore for CancelRpmAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            if raw_key == "sk-rpm-drop" {
                Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_rpm_drop"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    rpm: 10,
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }

        async fn check_and_incr_rpm(
            &self,
            _key_id: &str,
            limit: u32,
            _now_ms: u64,
        ) -> Result<gateway_store::RpmCheckResult, StoreError> {
            self.rpm_entered.notify_waiters();
            loop {
                let notified = self.gate_notify.notified();
                if self.gate_open.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            self.rpm_committed.fetch_add(1, Ordering::SeqCst);
            Ok(gateway_store::RpmCheckResult {
                allowed: true,
                current: 1,
                limit,
                retry_after_sec: 0,
                reset_at_ms: 1_800_000_060_000,
                reservation: Some(gateway_store::RpmReservation {
                    backend: gateway_store::RpmChargeBackend::Redis,
                    bucket: 30_000_000,
                    reset_at_ms: 1_800_000_060_000,
                }),
            })
        }

        async fn rollback_rpm_reservation(
            &self,
            key_id: &str,
            reservation: gateway_store::RpmReservation,
        ) {
            if key_id == "ak_rpm_drop"
                && reservation.backend == gateway_store::RpmChargeBackend::Redis
                && reservation.bucket == 30_000_000
                && reservation.reset_at_ms == 1_800_000_060_000
            {
                self.rollback_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-rpm-drop", None))
        }

        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct StubFleet {
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            self.routing.read().unwrap().clone()
        }
        fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StubLicense;
    impl CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &Path,
            _: &VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("rpm-handler-drop-rb");
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet {
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "total_retry_deadline_ms": 10_000
                }
            }),
        })),
    });
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());
    let rpm_entered = Arc::new(tokio::sync::Notify::new());
    let rpm_committed = Arc::new(AtomicUsize::new(0));
    let rollback_calls = Arc::new(AtomicUsize::new(0));
    let auth: Arc<dyn AuthStore> = Arc::new(CancelRpmAuth {
        gate_open: Arc::clone(&gate_open),
        gate_notify: Arc::clone(&gate_notify),
        rpm_entered: Arc::clone(&rpm_entered),
        rpm_committed: Arc::clone(&rpm_committed),
        rollback_calls: Arc::clone(&rollback_calls),
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let crag_client = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        fleet.clone(),
        Arc::new(StubLicense),
    ));
    let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(NoopPreDispatchGate);
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth),
        fleet.clone(),
        Arc::clone(&log_sink),
        Arc::clone(&pre_dispatch),
        Arc::clone(&crag_client),
        Arc::new(ApiDirectClient::new(Duration::from_secs(5))),
    ));
    let dp = GatewayDataPlane {
        engine,
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch,
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    let mut req_fut = Box::pin(app.oneshot(
        Request::post("/v1/messages")
            .header("x-api-key", "sk-rpm-drop")
            .header("anthropic-version", "2023-06-01")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"rpm-drop"}]}"#,
            ))
            .unwrap(),
    ));

    let entered = rpm_entered.notified();
    tokio::select! {
        _ = &mut req_fut => panic!("request finished while check_and_incr_rpm gate closed"),
        _ = entered => {}
    }

    // Simulate client disconnect cancelling the handler future BEFORE the timeout branch runs!
    drop(req_fut);

    assert_eq!(rpm_committed.load(Ordering::SeqCst), 0);
    assert_eq!(rollback_calls.load(Ordering::SeqCst), 0);
    assert_eq!(handover.in_flight_count(), 1);

    let mut drain_fut = Box::pin(handover.wait_inflight_drain(Duration::from_secs(2)));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut drain_fut)
            .await
            .is_err(),
        "wait_inflight_drain must wait for PendingRpmChargeGuard cleanup after handler drop"
    );

    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(drain_fut.await);
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(rpm_committed.load(Ordering::SeqCst), 1);
    assert_eq!(rollback_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unified_conc_timeout_mid_user_slot_does_not_leak_key_concurrency_slot() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerifier, NoopPreDispatchGate, PreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::RwLock;
    use std::sync::atomic::AtomicBool;

    struct DualSlotStallAuth {
        key_active: Arc<AtomicUsize>,
        stall_user_slot: AtomicBool,
    }

    struct SlotDropGuard(Option<Box<dyn FnOnce() + Send>>);
    impl Drop for SlotDropGuard {
        fn drop(&mut self) {
            if let Some(cb) = self.0.take() {
                cb();
            }
        }
    }

    #[async_trait]
    impl AuthStore for DualSlotStallAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            if raw_key == "sk-conc-cancel" {
                Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_conc_cancel"),
                    owner_id: Some(CompactString::const_new("u_conc_cancel")),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    max_concurrency: Some(1),
                    owner_max_concurrency: Some(1),
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            self.acquire_key_and_user_concurrency(key_id, max, None, 0)
                .await
        }

        async fn acquire_key_and_user_concurrency(
            &self,
            key_id: &str,
            key_max: u32,
            _user_id: Option<&str>,
            _user_max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let prev = self.key_active.fetch_add(1, Ordering::SeqCst);
            if key_max > 0 && prev >= key_max as usize {
                self.key_active.fetch_sub(1, Ordering::SeqCst);
                return Err(StoreError::ConcurrencyLimitExceeded {
                    key_id: key_id.to_owned(),
                    max: key_max,
                });
            }
            let active_ref = Arc::clone(&self.key_active);
            let mut key_guard = SlotDropGuard(Some(Box::new(move || {
                active_ref.fetch_sub(1, Ordering::SeqCst);
            })));
            if self.stall_user_slot.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let release_cb = key_guard.0.take();
            Ok(ConcurrencyPermit::new(
                key_id,
                "slot-dual-cancel",
                release_cb,
            ))
        }

        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct StubFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: RwLock<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            self.routing.read().unwrap().clone()
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("no token".into()))
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StubLicense;
    impl CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &Path,
            _: &VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("conc-cancel-leak");
    let up_router = Router::new().route(
        "/v1/messages",
        post(|| async {
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"id":"msg_conc_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":3}}"#,
                ))
                .unwrap()
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_srv = tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_router).await;
    });

    let mut vms = HashMap::new();
    vms.insert(
        "vm-conc".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-conc"),
            node_key: CompactString::const_new("claude_vm:vm-conc"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("http_mock"),
            proxy_url: Some(format!("http://{up_addr}")),
            account_id: Some(CompactString::const_new("acct-conc")),
            schedulable: true,
            proxy_ready: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet {
        vms,
        routing: RwLock::new(Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 0,
                    "total_retry_deadline_ms": 120
                }
            }),
        })),
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-conc-cancel"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:vm-conc"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-conc"),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:vm-conc"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-conc"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    member_order: 1,
                    prompt_mask_override: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let key_active = Arc::new(AtomicUsize::new(0));
    let auth_concrete = Arc::new(DualSlotStallAuth {
        key_active: Arc::clone(&key_active),
        stall_user_slot: AtomicBool::new(true),
    });
    let auth: Arc<dyn AuthStore> = auth_concrete.clone();
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let crag_client = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        fleet.clone(),
        Arc::new(StubLicense),
    ));
    let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(NoopPreDispatchGate);
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth),
        fleet.clone(),
        Arc::clone(&log_sink),
        Arc::clone(&pre_dispatch),
        Arc::clone(&crag_client),
        Arc::new(ApiDirectClient::new(Duration::from_secs(5))),
    ));
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch,
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    let req1 = Request::post("/v1/messages")
        .header("x-api-key", "sk-conc-cancel")
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"c1"}]}"#,
        ))
        .unwrap();
    let resp1 = app.clone().oneshot(req1).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(key_active.load(Ordering::SeqCst), 0);

    auth_concrete.stall_user_slot.store(false, Ordering::SeqCst);
    let req2 = Request::post("/v1/messages")
        .header("x-api-key", "sk-conc-cancel")
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"c2"}]}"#,
        ))
        .unwrap();
    let resp2 = app.oneshot(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(key_active.load(Ordering::SeqCst), 0);

    up_srv.abort();
}

/// Regression tests for `POST /v1/agent/sessions` blind cross-slot replay prevention:
/// 1. Post-2xx HTTP header `AgentSessionStreamEvent::Error` must NOT replay onto slot 2.
/// 2. Post-send request stream reset (before response headers) must NOT replay onto slot 2.
/// 3. Pre-send connect failure (`pre_send_slot_failure == true`) DOES safely switch to slot 2.
#[cfg(unix)]
#[tokio::test]
async fn agent_session_never_blindly_replays_post_send_or_post_2xx_errors_and_switches_pre_send() {
    use async_trait::async_trait;
    use gateway_bin::{DataplanePlatforms, GatewayDataPlane};
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit,
        DrainStats, FleetSnapshotStore, InflightMeta, LogSink, MASTER_API_KEY_ID,
        RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    struct AllowTestLicense;
    impl CragLicenseVerifier for AllowTestLicense {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct AgentReplayTestFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        tokens: HashMap<PathBuf, Arc<str>>,
    }

    impl FleetSnapshotStore for AgentReplayTestFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            self.tokens
                .get(path)
                .cloned()
                .ok_or_else(|| StoreError::NotFound(format!("missing token {}", path.display())))
        }
    }

    struct AgentReplayAuth {
        key: ApiKeyAuthRecord,
    }

    #[async_trait]
    impl AuthStore for AgentReplayAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok((raw_key == "sk-agent-replay-test").then(|| self.key.clone()))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct NullLogSink;

    #[async_trait]
    impl LogSink for NullLogSink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    fn make_vm_record(vm_id: &str, sock_path: PathBuf, tok_path: PathBuf) -> VmRuntimeRecord {
        VmRuntimeRecord {
            vm_id: CompactString::from(vm_id),
            node_key: CompactString::from(format!("claude_vm:{vm_id}")),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("crag"),
            crag_kernel_version: Some(CompactString::const_new("v2")),
            kernel_socket: Some(sock_path),
            worker_token_file: Some(tok_path),
            credentials_file: None,
            account_id: Some(CompactString::from(format!("acc_{vm_id}"))),
            plan_tier: None,
            proxy_id: None,
            proxy_url: None,
            proxy_ready: true,
            owner_id: None,
            schedulable: true,
            fingerprint_machine_id: None,
            guest_machine_id: None,
            is_kvm: false,
            virtual_cwd: None,
            slot_os_family: None,
            slot_work_root: None,
            slot_timezone: None,
            slot_locale: None,
            persona_preset: None,
            prompt_mask_override: None,
            model_denied_until: BTreeMap::new(),
            model_states: BTreeMap::new(),
            allowed_models: vec![],
            quota_group: None,
            model_group: None,
            bypass_model_group_quota: false,
            session_id_seed: None,
            slot_epoch: 0,
            kernel_capabilities: Vec::new(),
        }
    }

    fn make_node(
        vm_id: &str,
        weight_tier: u16,
        order: i32,
    ) -> (BackendNodeConfig, PoolMemberConfig) {
        let nk = CompactString::from(format!("claude_vm:{vm_id}"));
        let node = BackendNodeConfig {
            node_key: nk.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(vm_id),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier,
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
        };
        let member = PoolMemberConfig {
            node_key: nk,
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(vm_id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: Some(weight_tier),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };
        (node, member)
    }

    async fn spawn_ok_slot(
        sock_path: PathBuf,
        hits: Arc<AtomicUsize>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&sock_path).expect("bind ok slot sock");
        tokio::spawn(async move {
            let app = Router::new().route(
                "/internal/v1/agent/sessions",
                post(move |Json(body): Json<Value>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let kernel_sid =
                            body["session_id"].as_str().unwrap_or("ks_slot2").to_owned();
                        if !body["stream"].as_bool().unwrap_or(true) {
                            let payload = json!({
                                "type": "result",
                                "subtype": "success",
                                "session_id": kernel_sid,
                                "model": "claude-sonnet-4-6",
                                "usage": { "input_tokens": 100, "output_tokens": 25 },
                                "total_cost_usd": 0.01
                            });
                            return axum::response::IntoResponse::into_response((
                                StatusCode::OK,
                                Json(payload),
                            ));
                        }
                        let line1 = format!(
                            "{}\n",
                            json!({"type": "system", "subtype": "init", "session_id": kernel_sid})
                        );
                        let line2 = format!(
                            "{}\n",
                            json!({
                                "type": "result",
                                "subtype": "success",
                                "session_id": kernel_sid,
                                "model": "claude-sonnet-4-6",
                                "usage": { "input_tokens": 100, "output_tokens": 25 },
                                "total_cost_usd": 0.01
                            })
                        );
                        axum::response::Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
                            .body(Body::from_stream(stream::iter(vec![
                                Ok::<Bytes, Infallible>(Bytes::from(line1)),
                                Ok::<Bytes, Infallible>(Bytes::from(line2)),
                            ])))
                            .unwrap()
                    }
                }),
            );
            while let Ok((stream, _)) = listener.accept().await {
                let svc = app.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(
                            io,
                            hyper::service::service_fn(move |req| {
                                let mut s = svc.clone();
                                async move { tower::Service::call(&mut s, req).await }
                            }),
                        )
                        .await;
                });
            }
        })
    }

    // --- Case 1: Post-2xx stream error must NOT replay onto slot 2 ---
    {
        let tmp = TempDir::new("agent-no-replay-post-2xx");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let tok1 = tmp.path.join("tok-1");
        let tok2 = tmp.path.join("tok-2");
        let listener1 = UnixListener::bind(&sock1).unwrap();
        let slot1_hits = Arc::new(AtomicUsize::new(0));
        let slot1_hits_srv = Arc::clone(&slot1_hits);
        let srv1 = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener1.accept().await {
                let hits = Arc::clone(&slot1_hits_srv);
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    // Send valid HTTP 200 chunked header then abruptly close without terminator chunk
                    // so `drive_agent_session_stream` emits `AgentSessionStreamEvent::Error { status: 502 }`.
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        let slot2_hits = Arc::new(AtomicUsize::new(0));
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&slot2_hits)).await;

        let mut vms = HashMap::new();
        vms.insert(
            "vm-agent-1".to_owned(),
            Arc::new(make_vm_record("vm-agent-1", sock1, tok1.clone())),
        );
        vms.insert(
            "vm-agent-2".to_owned(),
            Arc::new(make_vm_record("vm-agent-2", sock2, tok2.clone())),
        );
        let mut tokens = HashMap::new();
        tokens.insert(tok1, Arc::from("tok-1"));
        tokens.insert(tok2, Arc::from("tok-2"));
        let fleet = Arc::new(AgentReplayTestFleet { vms, tokens });
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let (n1, m1) = make_node("vm-agent-1", 10, 1);
        let (n2, m2) = make_node("vm-agent-2", 5, 2);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-nr1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![n1, n2],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![m1, m2],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let auth: Arc<dyn AuthStore> = Arc::new(AgentReplayAuth {
            key: ApiKeyAuthRecord {
                id: CompactString::const_new(MASTER_API_KEY_ID),
                role: CompactString::const_new("master"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        });
        let crag = Arc::new(CragUdsClient::new(
            tmp.path.clone(),
            fleet.clone(),
            Arc::new(AllowTestLicense),
        ));
        let log_sink: Arc<dyn LogSink> = Arc::new(NullLogSink);
        let failover = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            fleet.clone(),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };
        let app = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::Anthropic,
                "127.0.0.1:1",
                Some(dp),
            )
            .with_dataplane_platforms(DataplanePlatforms::all()),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-replay-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(slot1_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            slot2_hits.load(Ordering::SeqCst),
            0,
            "post-2xx stream error on slot 1 must NOT replay onto slot 2"
        );
        assert_eq!(engine.health().active_leases, 0);
        srv1.abort();
        srv2.abort();
    }

    // --- Case 2: Post-send reset (before headers) must NOT replay onto slot 2 ---
    {
        let tmp = TempDir::new("agent-no-replay-post-send");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let tok1 = tmp.path.join("tok-1");
        let tok2 = tmp.path.join("tok-2");
        let listener1 = UnixListener::bind(&sock1).unwrap();
        let slot1_hits = Arc::new(AtomicUsize::new(0));
        let slot1_hits_srv = Arc::clone(&slot1_hits);
        let srv1 = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener1.accept().await {
                let hits = Arc::clone(&slot1_hits_srv);
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    drop(stream);
                });
            }
        });
        let slot2_hits = Arc::new(AtomicUsize::new(0));
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&slot2_hits)).await;

        let mut vms = HashMap::new();
        vms.insert(
            "vm-agent-1".to_owned(),
            Arc::new(make_vm_record("vm-agent-1", sock1, tok1.clone())),
        );
        vms.insert(
            "vm-agent-2".to_owned(),
            Arc::new(make_vm_record("vm-agent-2", sock2, tok2.clone())),
        );
        let mut tokens = HashMap::new();
        tokens.insert(tok1, Arc::from("tok-1"));
        tokens.insert(tok2, Arc::from("tok-2"));
        let fleet = Arc::new(AgentReplayTestFleet { vms, tokens });
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let (n1, m1) = make_node("vm-agent-1", 10, 1);
        let (n2, m2) = make_node("vm-agent-2", 5, 2);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-nr2"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![n1, n2],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![m1, m2],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let auth: Arc<dyn AuthStore> = Arc::new(AgentReplayAuth {
            key: ApiKeyAuthRecord {
                id: CompactString::const_new(MASTER_API_KEY_ID),
                role: CompactString::const_new("master"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        });
        let crag = Arc::new(CragUdsClient::new(
            tmp.path.clone(),
            fleet.clone(),
            Arc::new(AllowTestLicense),
        ));
        let log_sink: Arc<dyn LogSink> = Arc::new(NullLogSink);
        let failover = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            fleet.clone(),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };
        let app = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::Anthropic,
                "127.0.0.1:1",
                Some(dp),
            )
            .with_dataplane_platforms(DataplanePlatforms::all()),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-replay-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(slot1_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            slot2_hits.load(Ordering::SeqCst),
            0,
            "post-send reset on slot 1 must NOT replay onto slot 2"
        );
        assert_eq!(engine.health().active_leases, 0);
        srv1.abort();
        srv2.abort();
    }

    // --- Case 3: Pre-send connect failure DOES safely switch to slot 2 ---
    {
        let tmp = TempDir::new("agent-replay-pre-send");
        let missing_sock1 = tmp.path.join("vm-1-missing.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let tok1 = tmp.path.join("tok-1");
        let tok2 = tmp.path.join("tok-2");
        let slot2_hits = Arc::new(AtomicUsize::new(0));
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&slot2_hits)).await;

        let mut vms = HashMap::new();
        vms.insert(
            "vm-agent-1".to_owned(),
            Arc::new(make_vm_record("vm-agent-1", missing_sock1, tok1.clone())),
        );
        vms.insert(
            "vm-agent-2".to_owned(),
            Arc::new(make_vm_record("vm-agent-2", sock2, tok2.clone())),
        );
        let mut tokens = HashMap::new();
        tokens.insert(tok1, Arc::from("tok-1"));
        tokens.insert(tok2, Arc::from("tok-2"));
        let fleet = Arc::new(AgentReplayTestFleet { vms, tokens });
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let (n1, m1) = make_node("vm-agent-1", 10, 1);
        let (n2, m2) = make_node("vm-agent-2", 5, 2);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-nr3"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![n1, n2],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![m1, m2],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let auth: Arc<dyn AuthStore> = Arc::new(AgentReplayAuth {
            key: ApiKeyAuthRecord {
                id: CompactString::const_new(MASTER_API_KEY_ID),
                role: CompactString::const_new("master"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        });
        let crag = Arc::new(CragUdsClient::new(
            tmp.path.clone(),
            fleet.clone(),
            Arc::new(AllowTestLicense),
        ));
        let log_sink: Arc<dyn LogSink> = Arc::new(NullLogSink);
        let failover = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            fleet.clone(),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };
        let app = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::Anthropic,
                "127.0.0.1:1",
                Some(dp),
            )
            .with_dataplane_platforms(DataplanePlatforms::all()),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-replay-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = resp.into_body().collect().await.unwrap();
        assert_eq!(slot2_hits.load(Ordering::SeqCst), 1);
        assert_eq!(engine.health().active_leases, 0);
        srv2.abort();
    }

    // --- Case 4: Non-2xx JSON carrying terminal result/usage on slot 1 MUST NOT replay onto slot 2 ---
    {
        let tmp = TempDir::new("agent-replay-non2xx-result");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let tok1 = tmp.path.join("tok-1");
        let tok2 = tmp.path.join("tok-2");

        let slot1_hits = Arc::new(AtomicUsize::new(0));
        let slot2_hits = Arc::new(AtomicUsize::new(0));
        let l1 = UnixListener::bind(&sock1).unwrap();
        let h1 = Arc::clone(&slot1_hits);
        let srv1 = tokio::spawn(async move {
            while let Ok((mut stream, _)) = l1.accept().await {
                h1.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf).await;
                let body = serde_json::json!({
                    "type": "result",
                    "subtype": "error_during_execution",
                    "is_error": true,
                    "result": "tool committed before 503",
                    "model": "claude-sonnet-4-6",
                    "usage": { "input_tokens": 12, "output_tokens": 5 }
                })
                .to_string();
                let raw = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&slot2_hits)).await;

        let mut vms = HashMap::new();
        vms.insert(
            "vm-agent-1".to_owned(),
            Arc::new(make_vm_record("vm-agent-1", sock1, tok1.clone())),
        );
        vms.insert(
            "vm-agent-2".to_owned(),
            Arc::new(make_vm_record("vm-agent-2", sock2, tok2.clone())),
        );
        let mut tokens: HashMap<PathBuf, Arc<str>> = HashMap::new();
        tokens.insert(tok1, Arc::<str>::from("tok-1"));
        tokens.insert(tok2, Arc::<str>::from("tok-2"));
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(AgentReplayTestFleet { vms, tokens });
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let (n1, m1) = make_node("vm-agent-1", 10, 1);
        let (n2, m2) = make_node("vm-agent-2", 5, 2);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-nr4"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![n1, n2],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![m1, m2],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let auth: Arc<dyn AuthStore> = Arc::new(AgentReplayAuth {
            key: ApiKeyAuthRecord {
                id: CompactString::const_new(MASTER_API_KEY_ID),
                role: CompactString::const_new("master"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        });
        let crag = Arc::new(CragUdsClient::new(
            tmp.path.clone(),
            fleet.clone(),
            Arc::new(AllowTestLicense),
        ));
        let log_sink: Arc<dyn LogSink> = Arc::new(NullLogSink);
        let failover = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            fleet.clone(),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };
        let app = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::Anthropic,
                "127.0.0.1:1",
                Some(dp),
            )
            .with_dataplane_platforms(DataplanePlatforms::all()),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-replay-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let _ = resp.into_body().collect().await.unwrap();
        assert_eq!(slot1_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            slot2_hits.load(Ordering::SeqCst),
            0,
            "503 JSON carrying terminal result/usage must NEVER replay onto slot 2"
        );
        assert_eq!(engine.health().active_leases, 0);
        srv1.abort();
        srv2.abort();
    }

    // --- Case 5: Local CRAG `403 license_*` denial must fail closed WITHOUT replaying and
    //     WITHOUT applying upstream `AuthError` cooldown or failure strike to the selected slot! ---
    {
        struct DenyTestLicense;
        impl CragLicenseVerifier for DenyTestLicense {
            fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
                CragLicenseVerdict::Denied {
                    code: CompactString::const_new("license_expired"),
                    status: 403,
                    message: "Local CRAG license expired".to_owned(),
                }
            }
        }

        let tmp = TempDir::new("agent-replay-license-no-auth-cooldown");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let tok1 = tmp.path.join("tok-1");
        let tok2 = tmp.path.join("tok-2");
        let mut vms = HashMap::new();
        vms.insert(
            "vm-agent-1".to_owned(),
            Arc::new(make_vm_record("vm-agent-1", sock1, tok1)),
        );
        vms.insert(
            "vm-agent-2".to_owned(),
            Arc::new(make_vm_record("vm-agent-2", sock2, tok2)),
        );
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(AgentReplayTestFleet {
            vms,
            tokens: HashMap::new(),
        });
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let (n1, m1) = make_node("vm-agent-1", 10, 1);
        let (n2, m2) = make_node("vm-agent-2", 5, 2);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-nr5"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![n1, n2],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![m1, m2],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let auth: Arc<dyn AuthStore> = Arc::new(AgentReplayAuth {
            key: ApiKeyAuthRecord {
                id: CompactString::const_new(MASTER_API_KEY_ID),
                role: CompactString::const_new("master"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        });
        let crag = Arc::new(CragUdsClient::new(
            tmp.path.clone(),
            fleet.clone(),
            Arc::new(DenyTestLicense),
        ));
        let log_sink: Arc<dyn LogSink> = Arc::new(NullLogSink);
        let failover = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            fleet.clone(),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };
        let app = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::Anthropic,
                "127.0.0.1:1",
                Some(dp),
            )
            .with_dataplane_platforms(DataplanePlatforms::all()),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-replay-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body_val: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body_val["error"]["code"], "license_expired");
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(
            engine.node_health_snapshot("claude_vm:vm-agent-1"),
            (0, 0, false, 0),
            "local license denial must NOT apply AuthError cooldown or failure strike to vm-agent-1"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn agent_session_crag_license_variants_billing_artifacts_and_max_switches_zero() {
    use async_trait::async_trait;
    use gateway_bin::{DataplanePlatforms, GatewayDataPlane};
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit,
        DrainStats, FleetSnapshotStore, InflightMeta, LogSink, MASTER_API_KEY_ID,
        RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use tokio::net::UnixListener;

    struct AllowAllLicense;
    impl CragLicenseVerifier for AllowAllLicense {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct ConfigurableFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        tokens: HashMap<PathBuf, Arc<str>>,
        routing: Arc<RoutingSnapshot>,
    }

    impl FleetSnapshotStore for ConfigurableFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing)
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            self.tokens
                .get(path)
                .cloned()
                .ok_or_else(|| StoreError::NotFound(format!("missing token {}", path.display())))
        }
    }

    struct TestAuth {
        key: ApiKeyAuthRecord,
    }
    #[async_trait]
    impl AuthStore for TestAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok((raw_key == "sk-agent-r3-test").then(|| self.key.clone()))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct NullSink;
    #[async_trait]
    impl LogSink for NullSink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    fn make_vm(vm_id: &str, sock_path: PathBuf, tok_path: PathBuf) -> VmRuntimeRecord {
        VmRuntimeRecord {
            vm_id: CompactString::from(vm_id),
            node_key: CompactString::from(format!("claude_vm:{vm_id}")),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("crag"),
            crag_kernel_version: Some(CompactString::const_new("v2")),
            kernel_socket: Some(sock_path),
            worker_token_file: Some(tok_path),
            credentials_file: None,
            account_id: Some(CompactString::from(format!("acc_{vm_id}"))),
            plan_tier: None,
            proxy_id: None,
            proxy_url: None,
            proxy_ready: true,
            owner_id: None,
            schedulable: true,
            fingerprint_machine_id: None,
            guest_machine_id: None,
            is_kvm: false,
            virtual_cwd: None,
            slot_os_family: None,
            slot_work_root: None,
            slot_timezone: None,
            slot_locale: None,
            persona_preset: None,
            prompt_mask_override: None,
            model_denied_until: BTreeMap::new(),
            model_states: BTreeMap::new(),
            allowed_models: vec![],
            quota_group: None,
            model_group: None,
            bypass_model_group_quota: false,
            session_id_seed: None,
            slot_epoch: 0,
            kernel_capabilities: Vec::new(),
        }
    }

    fn make_node(
        vm_id: &str,
        weight_tier: u16,
        order: i32,
    ) -> (BackendNodeConfig, PoolMemberConfig) {
        let nk = CompactString::from(format!("claude_vm:{vm_id}"));
        let node = BackendNodeConfig {
            node_key: nk.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(vm_id),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier,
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
        };
        let member = PoolMemberConfig {
            node_key: nk,
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(vm_id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: Some(weight_tier),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };
        (node, member)
    }

    async fn spawn_ok_slot(
        sock_path: PathBuf,
        hits: Arc<AtomicUsize>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&sock_path).expect("bind ok slot sock");
        tokio::spawn(async move {
            let app = Router::new().route(
                "/internal/v1/agent/sessions",
                post(move |Json(body): Json<Value>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let kernel_sid =
                            body["session_id"].as_str().unwrap_or("ks_slot2").to_owned();
                        if !body["stream"].as_bool().unwrap_or(true) {
                            let payload = json!({
                                "type": "result",
                                "subtype": "success",
                                "session_id": kernel_sid,
                                "model": "claude-sonnet-4-6",
                                "usage": { "input_tokens": 100, "output_tokens": 25 },
                                "total_cost_usd": 0.01
                            });
                            return axum::response::IntoResponse::into_response((
                                StatusCode::OK,
                                Json(payload),
                            ));
                        }
                        let line1 = format!(
                            "{}\n",
                            json!({"type": "system", "subtype": "init", "session_id": kernel_sid})
                        );
                        let line2 = format!(
                            "{}\n",
                            json!({
                                "type": "result",
                                "subtype": "success",
                                "session_id": kernel_sid,
                                "model": "claude-sonnet-4-6",
                                "usage": { "input_tokens": 100, "output_tokens": 25 },
                                "total_cost_usd": 0.01
                            })
                        );
                        axum::response::Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
                            .body(Body::from_stream(stream::iter(vec![
                                Ok::<Bytes, Infallible>(Bytes::from(line1)),
                                Ok::<Bytes, Infallible>(Bytes::from(line2)),
                            ])))
                            .unwrap()
                    }
                }),
            );
            while let Ok((stream, _)) = listener.accept().await {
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
        })
    }

    async fn spawn_json_slot_with_headers(
        sock_path: PathBuf,
        hits: Arc<AtomicUsize>,
        status: StatusCode,
        extra_headers: Vec<(&'static str, &'static str)>,
        body: Value,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&sock_path).expect("bind json slot sock");
        tokio::spawn(async move {
            let app = Router::new().route(
                "/internal/v1/agent/sessions",
                post(move || {
                    let hits = Arc::clone(&hits);
                    let extra_headers = extra_headers.clone();
                    let body = body.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let mut resp =
                            axum::response::IntoResponse::into_response((status, Json(body)));
                        for (k, v) in extra_headers {
                            resp.headers_mut().append(
                                header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                                header::HeaderValue::from_static(v),
                            );
                        }
                        resp
                    }
                }),
            );
            while let Ok((stream, _)) = listener.accept().await {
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
        })
    }

    async fn spawn_json_slot(
        sock_path: PathBuf,
        hits: Arc<AtomicUsize>,
        status: StatusCode,
        body: Value,
    ) -> tokio::task::JoinHandle<()> {
        spawn_json_slot_with_headers(sock_path, hits, status, vec![], body).await
    }

    async fn spawn_raw_slot(
        sock_path: PathBuf,
        hits: Arc<AtomicUsize>,
        status: StatusCode,
        raw_body: &'static [u8],
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&sock_path).expect("bind raw slot sock");
        tokio::spawn(async move {
            let app = Router::new().route(
                "/internal/v1/agent/sessions",
                post(move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        axum::response::Response::builder()
                            .status(status)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(raw_body))
                            .unwrap()
                    }
                }),
            );
            while let Ok((stream, _)) = listener.accept().await {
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
        })
    }

    async fn build_agent_app_with_opts(
        tmp_path: PathBuf,
        sock1: PathBuf,
        sock2: PathBuf,
        routing_raw: Value,
        restoring: Arc<std::sync::atomic::AtomicBool>,
        max_body_bytes: Option<usize>,
    ) -> (Router, Arc<SchedulerEngine>) {
        let tok1 = tmp_path.join("tok-1");
        let tok2 = tmp_path.join("tok-2");
        let mut vms = HashMap::new();
        vms.insert(
            "vm-agent-1".to_owned(),
            Arc::new(make_vm("vm-agent-1", sock1, tok1.clone())),
        );
        vms.insert(
            "vm-agent-2".to_owned(),
            Arc::new(make_vm("vm-agent-2", sock2, tok2.clone())),
        );
        let mut tokens: HashMap<PathBuf, Arc<str>> = HashMap::new();
        tokens.insert(tok1, Arc::from("tok-1"));
        tokens.insert(tok2, Arc::from("tok-2"));
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(ConfigurableFleet {
            vms,
            tokens,
            routing: Arc::new(RoutingSnapshot {
                version: 1,
                loaded_at_ms: 1,
                raw: routing_raw,
            }),
        });
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let (n1, m1) = make_node("vm-agent-1", 10, 1);
        let (n2, m2) = make_node("vm-agent-2", 5, 2);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-r3"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![n1, n2],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![m1, m2],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let auth: Arc<dyn AuthStore> = Arc::new(TestAuth {
            key: ApiKeyAuthRecord {
                id: CompactString::const_new(MASTER_API_KEY_ID),
                role: CompactString::const_new("master"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
        });
        let crag = Arc::new(CragUdsClient::new(
            tmp_path,
            fleet.clone(),
            Arc::new(AllowAllLicense),
        ));
        let log_sink: Arc<dyn LogSink> = Arc::new(NullSink);
        let failover = Arc::new(FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            fleet.clone(),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };
        let mut http_state = GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all())
        .with_restoring(restoring);
        if let Some(limit) = max_body_bytes {
            http_state = http_state.with_max_body_bytes(limit);
        }
        let app = build_gateway_router(http_state);
        (app, engine)
    }

    async fn build_agent_app_with_restoring(
        tmp_path: PathBuf,
        sock1: PathBuf,
        sock2: PathBuf,
        routing_raw: Value,
        restoring: Arc<std::sync::atomic::AtomicBool>,
    ) -> (Router, Arc<SchedulerEngine>) {
        build_agent_app_with_opts(tmp_path, sock1, sock2, routing_raw, restoring, None).await
    }

    async fn build_agent_app(
        tmp_path: PathBuf,
        sock1: PathBuf,
        sock2: PathBuf,
        routing_raw: Value,
    ) -> (Router, Arc<SchedulerEngine>) {
        build_agent_app_with_restoring(
            tmp_path,
            sock1,
            sock2,
            routing_raw,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
    }

    // --- Case 6a: Upstream 403 with `error.type = license_invalid` must NOT replay and must NOT cool down slot ---
    {
        let tmp = TempDir::new("agent-r3-lic-type");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::FORBIDDEN,
            json!({"type": "error", "error": {"type": "license_invalid", "message": "CRAG license rejected"}}),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(s1.load(Ordering::SeqCst), 1);
        assert_eq!(s2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(
            engine.node_health_snapshot("claude_vm:vm-agent-1"),
            (0, 0, false, 0)
        );
        srv1.abort();
        srv2.abort();
    }

    // --- Case 6b: Upstream 403 with top-level `code = license_expired` must NOT replay and must NOT cool down slot ---
    {
        let tmp = TempDir::new("agent-r3-lic-top");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::FORBIDDEN,
            json!({"code": "license_expired", "message": "license expired"}),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(s1.load(Ordering::SeqCst), 1);
        assert_eq!(s2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(
            engine.node_health_snapshot("claude_vm:vm-agent-1"),
            (0, 0, false, 0)
        );
        srv1.abort();
        srv2.abort();
    }

    // --- Case 7a & 7b: 503 with `modelUsage` + `total_cost_usd` or `total_cost_usd` alone must NEVER replay ---
    for (label, body) in [
        (
            "modelUsage_and_cost",
            json!({
                "type": "error",
                "error": {"code": "overloaded", "message": "execution interrupted"},
                "modelUsage": {"claude-sonnet-4-6": {"inputTokens": 120, "outputTokens": 45}},
                "total_cost_usd": 0.012
            }),
        ),
        (
            "cost_only",
            json!({
                "type": "error",
                "error": {"code": "overloaded", "message": "busy"},
                "total_cost_usd": 0.004
            }),
        ),
    ] {
        let tmp = TempDir::new(label);
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::SERVICE_UNAVAILABLE,
            body,
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{label}");
        assert_eq!(s1.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(s2.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(engine.health().active_leases, 0, "{label}");
        srv1.abort();
        srv2.abort();
    }

    // --- Case 7c: Explicit `x-crag-execution-phase: pre_execution` + unambiguous 503 `overloaded` DOES safely switch to slot 2 ---
    {
        let tmp = TempDir::new("agent-r3-explicit-503");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot_with_headers(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::SERVICE_UNAVAILABLE,
            vec![("x-crag-execution-phase", "pre_execution")],
            json!({"type": "error", "error": {"type": "overloaded_error", "code": "overloaded", "message": "Overloaded"}}),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(s1.load(Ordering::SeqCst), 1);
        assert_eq!(s2.load(Ordering::SeqCst), 1);
        assert_eq!(engine.health().active_leases, 0);
        srv1.abort();
        srv2.abort();
    }

    // --- Case 7d: Generic 429/503/403 WITHOUT `x-crag-execution-phase: pre_execution` (or with conflicting
    //     duplicate headers) MUST fail closed: NEVER replay onto slot 2 and NEVER rewrite 429 to 503 ---
    for (label, status, hdrs, body) in [
        (
            "missing_phase_429",
            StatusCode::TOO_MANY_REQUESTS,
            vec![],
            json!({"type": "error", "error": {"type": "rate_limit_error", "code": "rate_limit_error", "message": "busy"}}),
        ),
        (
            "missing_phase_503",
            StatusCode::SERVICE_UNAVAILABLE,
            vec![],
            json!({"type": "error", "error": {"type": "overloaded_error", "code": "overloaded", "message": "Overloaded"}}),
        ),
        (
            "missing_phase_403",
            StatusCode::FORBIDDEN,
            vec![],
            json!({"type": "error", "error": {"type": "permission_error", "code": "permission_denied", "message": "denied"}}),
        ),
        (
            "conflicting_phase_429",
            StatusCode::TOO_MANY_REQUESTS,
            vec![
                ("x-crag-execution-phase", "pre_execution"),
                ("x-crag-execution-phase", "started"),
            ],
            json!({"type": "error", "error": {"type": "rate_limit_error", "code": "rate_limited", "message": "busy"}}),
        ),
    ] {
        let tmp = TempDir::new(label);
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot_with_headers(
            sock1.clone(),
            Arc::clone(&s1),
            status,
            hdrs,
            body.clone(),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{label}");
        let raw = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&raw).unwrap();
        assert_ne!(val["error"]["code"], "pool_capacity_exhausted", "{label}");
        assert_eq!(s1.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(s2.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(engine.health().active_leases, 0, "{label}");
        srv1.abort();
        srv2.abort();
    }

    // --- Case 8: Live `routing.failover.max_account_switches = 0` forbids switching on pre-send connect failure AND 429 ---
    {
        let routing_zero = json!({ "failover": { "max_account_switches": 0 } });

        // 8a: Pre-send connect failure on missing socket
        let tmp_conn = TempDir::new("agent-r3-noswitch-conn");
        let missing_sock1 = tmp_conn.path.join("missing-vm-1.sock");
        let sock2 = tmp_conn.path.join("vm-2.sock");
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(
            tmp_conn.path.clone(),
            missing_sock1,
            sock2,
            routing_zero.clone(),
        )
        .await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_server_error());
        assert_eq!(s2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);
        srv2.abort();

        // 8b: Explicit pre-execution 429 rate_limited
        let tmp_429 = TempDir::new("agent-r3-noswitch-429");
        let sock1 = tmp_429.path.join("vm-1.sock");
        let sock2 = tmp_429.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot_with_headers(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::TOO_MANY_REQUESTS,
            vec![("x-crag-execution-phase", "pre_execution")],
            json!({"type": "error", "error": {"type": "rate_limit_error", "code": "rate_limited", "message": "busy"}}),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp_429.path.clone(), sock1, sock2, routing_zero).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(s1.load(Ordering::SeqCst), 1);
        assert_eq!(s2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);
        srv1.abort();
        srv2.abort();
    }

    // --- Case 9: Mixed / conflicting / nested-details / standalone-modelUsage 503 envelopes must NEVER replay onto slot 2 ---
    for (label, body) in [
        (
            "nested_error_details_usage",
            json!({
                "type": "error",
                "error": {
                    "type": "overloaded_error",
                    "code": "overloaded",
                    "message": "busy",
                    "details": { "modelUsage": { "claude-sonnet-4-6": { "inputTokens": 42 } }, "total_cost_usd": 0.01 }
                }
            }),
        ),
        (
            "conflicting_type_and_unknown_code",
            json!({
                "type": "error",
                "error": { "type": "overloaded_error", "code": "upstream_error", "message": "failed" }
            }),
        ),
        (
            "standalone_model_usage_only",
            json!({
                "type": "error",
                "error": { "type": "overloaded_error", "code": "overloaded", "message": "busy" },
                "modelUsage": { "claude-sonnet-4-6": { "inputTokens": 120, "outputTokens": 45 } }
            }),
        ),
        (
            "generic_service_unavailable",
            json!({
                "type": "error",
                "error": { "code": "service_unavailable", "message": "unavailable" }
            }),
        ),
    ] {
        let tmp = TempDir::new(label);
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::SERVICE_UNAVAILABLE,
            body,
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{label}");
        assert_eq!(s1.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(s2.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(engine.health().active_leases, 0, "{label}");
        srv1.abort();
        srv2.abort();
    }

    // --- Case 10: Raw wire-byte duplicate JSON keys MUST fail closed and NEVER replay onto slot 2 ---
    for (label, raw_body) in [
        (
            "dup_top_error_key",
            br#"{"type":"error","error":{"code":"error_during_execution","message":"partial","total_cost_usd":0.02},"error":{"type":"overloaded_error","code":"overloaded","message":"busy"}}"#.as_slice(),
        ),
        (
            "dup_nested_code_key",
            br#"{"type":"error","error":{"type":"overloaded_error","code":"upstream_error","code":"overloaded","message":"busy"}}"#.as_slice(),
        ),
        (
            "dup_unicode_escaped_key",
            br#"{"type":"error","error":{"type":"overloaded_error","code":"upstream_error","cod\u0065":"overloaded","message":"busy"}}"#.as_slice(),
        ),
    ] {
        let tmp = TempDir::new(label);
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_raw_slot(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::SERVICE_UNAVAILABLE,
            raw_body,
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{label}");
        assert_eq!(s1.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(s2.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(engine.health().active_leases, 0, "{label}");
        srv1.abort();
        srv2.abort();
    }

    // --- Case 11: Non-stream 429/529 rewrite to `503 pool_capacity_exhausted` ONLY when pure pre-execution ---
    // (a) Post-execution / ambiguous 429 (with usage or non-pre-execution code) MUST pass through verbatim as 429.
    for (label, body) in [
        (
            "429_with_usage",
            json!({
                "type": "error",
                "error": { "type": "rate_limit_error", "code": "rate_limit_error", "message": "after execution" },
                "usage": { "input_tokens": 12, "output_tokens": 3 }
            }),
        ),
        (
            "429_ambiguous_non_pre_exec",
            json!({
                "type": "error",
                "error": { "type": "upstream_error", "code": "upstream_rate_limit", "message": "mid-turn limit" }
            }),
        ),
    ] {
        let tmp = TempDir::new(label);
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::TOO_MANY_REQUESTS,
            body.clone(),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "{label}");
        let raw = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(val["error"]["code"], body["error"]["code"], "{label}");
        assert_eq!(val["error"]["message"], body["error"]["message"], "{label}");
        assert_eq!(val.get("usage"), body.get("usage"), "{label}");
        assert_ne!(val["error"]["code"], "pool_capacity_exhausted", "{label}");
        assert_eq!(s1.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(s2.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(engine.health().active_leases, 0, "{label}");
        srv1.abort();
        srv2.abort();
    }

    // (b) Pure pre-execution 429 (explicit header + strict body) without usage when retries exhausted still maps to 503 `pool_capacity_exhausted`.
    {
        let tmp = TempDir::new("429_pure_pre_exec_exhausted");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_json_slot_with_headers(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::TOO_MANY_REQUESTS,
            vec![("x-crag-execution-phase", "pre_execution")],
            json!({
                "type": "error",
                "error": { "type": "rate_limit_error", "code": "rate_limited", "message": "busy" }
            }),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(
            tmp.path.clone(),
            sock1,
            sock2,
            json!({ "failover": { "max_account_switches": 0 } }),
        )
        .await;
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let raw = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(val["error"]["code"], "pool_capacity_exhausted");
        assert_eq!(s1.load(Ordering::SeqCst), 1);
        assert_eq!(s2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);
        srv1.abort();
        srv2.abort();
    }

    // --- Case 12: Dot-segment Agent Sessions paths (`/v1/./agent/sessions`, `/v1/foo/../agent/sessions`)
    //     MUST match Rust `handle_agent_sessions_http` and enforce no-blind-replay ---
    for path in [
        "/v1/./agent/sessions",
        "/v1/foo/../agent/sessions",
        "/%2e/agent/sessions",
    ] {
        let tmp = TempDir::new("agent-dot-segment");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let body = json!({
            "type": "error",
            "error": { "type": "rate_limit_error", "code": "rate_limit_error", "message": "after execution" },
            "usage": { "input_tokens": 9, "output_tokens": 2 }
        });
        let srv1 = spawn_json_slot(
            sock1.clone(),
            Arc::clone(&s1),
            StatusCode::TOO_MANY_REQUESTS,
            body.clone(),
        )
        .await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app(tmp.path.clone(), sock1, sock2, json!({})).await;
        let resp = app
            .oneshot(
                Request::post(path)
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "path={path}");
        assert_eq!(s1.load(Ordering::SeqCst), 1, "path={path}");
        assert_eq!(s2.load(Ordering::SeqCst), 0, "path={path}");
        assert_eq!(engine.health().active_leases, 0, "path={path}");
        srv1.abort();
        srv2.abort();
    }

    // --- Case 13: Restore-in-progress 429 guard rejects all canonical & normalized Agent Sessions
    //     routes with zero upstream dispatches, and dispatches normally once restore clears ---
    {
        let tmp = TempDir::new("agent-restore-guard");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_ok_slot(sock1.clone(), Arc::clone(&s1)).await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let restoring = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (app, engine) = build_agent_app_with_restoring(
            tmp.path.clone(),
            sock1,
            sock2,
            json!({}),
            Arc::clone(&restoring),
        )
        .await;

        for path in [
            "/v1/agent/sessions",
            "/agent/sessions",
            "/v1/./agent/sessions",
            "/v1/foo/../agent/sessions",
            "/%2e/v1/agent/sessions",
            "/a/%2e%2e/v1/agent/sessions",
            "/%2e/agent/sessions",
            "/a/%2e%2e/agent/sessions",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::post(path)
                        .header("x-api-key", "sk-agent-r3-test")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "path={path}");
            assert_eq!(
                resp.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
                Some("1"),
                "path={path}"
            );
            let raw = resp.into_body().collect().await.unwrap().to_bytes();
            let val: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(val["error"]["code"], "restore_in_progress", "path={path}");
            assert_eq!(s1.load(Ordering::SeqCst), 0, "path={path}");
            assert_eq!(s2.load(Ordering::SeqCst), 0, "path={path}");
            assert_eq!(engine.health().active_leases, 0, "path={path}");
        }

        restoring.store(false, Ordering::Release);
        let ok_resp = app
            .oneshot(
                Request::post("/%2e/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"hi","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(s1.load(Ordering::SeqCst), 1);
        assert_eq!(s2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);

        srv1.abort();
        srv2.abort();
    }

    // --- Case 14: Boundary-size 413 `body_too_large` after injecting `session_id`/`request_id`
    //     never touches upstream slots and never penalizes/cools down healthy slot 1 ---
    {
        let tmp = TempDir::new("agent-boundary-413");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let s1 = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv1 = spawn_ok_slot(sock1.clone(), Arc::clone(&s1)).await;
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, engine) = build_agent_app_with_opts(
            tmp.path.clone(),
            sock1,
            sock2,
            json!({ "failover": { "max_account_switches": 0 } }),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Some(200),
        )
        .await;

        let boundary_body = json!({
            "prompt": "a".repeat(151),
            "stream": false
        })
        .to_string();
        assert!(boundary_body.len() <= 200);

        for attempt in 0..5 {
            let resp = app
                .clone()
                .oneshot(
                    Request::post("/v1/agent/sessions")
                        .header("x-api-key", "sk-agent-r3-test")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(boundary_body.clone()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::PAYLOAD_TOO_LARGE,
                "attempt={attempt}"
            );
            let raw = resp.into_body().collect().await.unwrap().to_bytes();
            let val: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(val["error"]["code"], "body_too_large", "attempt={attempt}");
            assert_eq!(s1.load(Ordering::SeqCst), 0, "attempt={attempt}");
            assert_eq!(s2.load(Ordering::SeqCst), 0, "attempt={attempt}");
            assert_eq!(engine.health().active_leases, 0, "attempt={attempt}");
        }

        let valid_resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prompt":"ok","stream":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(valid_resp.status(), StatusCode::OK);
        assert_eq!(s1.load(Ordering::SeqCst), 1);
        assert_eq!(s2.load(Ordering::SeqCst), 0);
        assert_eq!(engine.health().active_leases, 0);

        srv1.abort();
        srv2.abort();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_gemini_images_failoverable_404_switches_account_and_non_failoverable_404_stops() {
    use async_trait::async_trait;
    use axum::routing::post;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, MASTER_API_KEY_ID, RequestAttemptRow, RequestDebugRow, RoutingSnapshot,
        StoreError, UsageLogRow, VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
        FailoverRunner, PriceCatalog,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use tokio::net::UnixListener;

    struct AllowAll;
    impl CragLicenseVerifier for AllowAll {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct SimpleAuth {
        key: ApiKeyAuthRecord,
    }
    #[async_trait]
    impl AuthStore for SimpleAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok((raw_key == "sk-gem-404-fo").then(|| self.key.clone()))
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StaticFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
        routing: Arc<RoutingSnapshot>,
    }
    impl FleetSnapshotStore for StaticFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing)
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Ok(Arc::from("tok"))
        }
    }

    let tmp = TempDir::new("gem-img-404-fo");
    let gem_sock = tmp.path.join("craggemini-404-fo.sock");
    let gem_listener = UnixListener::bind(&gem_sock).unwrap();

    let failoverable_404 = Arc::new(AtomicBool::new(true));
    let visited = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let fo_flag = Arc::clone(&failoverable_404);
    let visited_srv = Arc::clone(&visited);
    let gem_srv = tokio::spawn(async move {
        let app = axum::Router::new().fallback(post(move |req: axum::extract::Request| {
            let fo_flag = Arc::clone(&fo_flag);
            let visited_srv = Arc::clone(&visited_srv);
            async move {
                let path = req.uri().path().to_owned();
                if path == "/infer-admit" {
                    return axum::response::Response::new(Body::from(r#"{"allowed":true}"#));
                }
                let acct = req
                    .headers()
                    .get("x-account-id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
                    .unwrap_or_else(|| path.clone());
                visited_srv.lock().unwrap().push(acct.clone());
                if acct.contains("gacct_1") || path.contains("gacct_1") {
                    let body = json!({
                        "code": "model_not_found",
                        "error": "Unknown model ID: gemini-nano-banana-3",
                        "failoverable": fo_flag.load(Ordering::SeqCst),
                        "retryable": false,
                        "source": "acp",
                    });
                    return axum::response::Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap();
                }
                let ok_body = json!({
                    "created": 1700000000,
                    "data": [{ "b64_json": "RkFLRV9KUEVH" }],
                });
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(ok_body.to_string()))
                    .unwrap()
            }
        }));
        while let Ok((stream, _)) = gem_listener.accept().await {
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

    let mut vms = HashMap::new();
    for (id, acct) in [("genv-1", "gacct_1"), ("genv-2", "gacct_2")] {
        vms.insert(
            id.to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::new(id),
                node_key: CompactString::new(format!("gemini_env:{id}")),
                status: CompactString::const_new("running"),
                dataplane: CompactString::const_new("gemini"),
                kernel_socket: Some(gem_sock.clone()),
                account_id: Some(CompactString::new(acct)),
                schedulable: true,
                proxy_ready: true,
                model_denied_until: BTreeMap::new(),
                model_states: BTreeMap::new(),
                ..Default::default()
            }),
        );
    }

    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StaticFleet {
        vms,
        routing: Arc::new(RoutingSnapshot {
            version: 1,
            loaded_at_ms: 1,
            raw: json!({
                "failover": {
                    "max_account_switches": 2,
                    "max_accounts_per_request": 2,
                    "first_byte_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 5000,
                    "total_retry_deadline_ms": 5000
                },
                "gemini": {
                    "failover": {
                        "max_account_switches": 2,
                        "first_byte_timeout_ms": 5000,
                        "stream_idle_timeout_ms": 5000
                    }
                }
            }),
        }),
    });

    let auth: Arc<dyn AuthStore> = Arc::new(SimpleAuth {
        key: ApiKeyAuthRecord {
            id: CompactString::const_new(MASTER_API_KEY_ID),
            role: CompactString::const_new("master"),
            status: CompactString::const_new("active"),
            ..Default::default()
        },
    });
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gem-img-404"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-1"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 100,
                    auto_weight_tier: None,
                    sub_weight: 100,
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
                },
                BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-2"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-2"),
                    provider: Provider::Google,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 10,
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
                },
            ],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv-1"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv-2"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-2"),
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
        },
        ..Default::default()
    });

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::new(AllowAll),
    ));
    let gemini_client = Arc::new(
        CragGeminiClient::new(
            tmp.path.clone(),
            Arc::clone(&fleet),
            Arc::clone(&api_direct),
        )
        .with_host_socket(gem_sock.clone())
        .with_craggemini_socket(gem_sock),
    );
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            Arc::clone(&fleet),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            api_direct,
        )
        .with_gemini_client(gemini_client),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::All,
            "127.0.0.1:1".to_owned(),
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    // 1. Failoverable 404 on genv-1 must switch to genv-2 and return 200 OK
    let (st_ok, _, body_ok) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/images/generations")
                    .header("x-api-key", "sk-gem-404-fo")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"gemini-nano-banana-3","prompt":"yellow star","response_format":"b64_json"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK, "body_ok={body_ok}");
    assert_eq!(body_ok["data"][0]["b64_json"], "RkFLRV9KUEVH");
    assert_eq!(
        visited.lock().unwrap().as_slice(),
        &["gacct_1".to_owned(), "gacct_2".to_owned()]
    );
    assert_eq!(engine.health().active_leases, 0);

    // 2. Non-failoverable 404 on genv-1 must stop immediately on attempt 1
    visited.lock().unwrap().clear();
    failoverable_404.store(false, Ordering::SeqCst);
    let (st_stop, _, body_stop) = resp_json_and_status(
        app.oneshot(
            Request::post("/v1/images/generations")
                .header("x-api-key", "sk-gem-404-fo")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"gemini-nano-banana-3","prompt":"yellow star","response_format":"b64_json"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st_stop, StatusCode::NOT_FOUND, "body_stop={body_stop}");
    assert_eq!(visited.lock().unwrap().as_slice(), &["gacct_1".to_owned()]);
    assert_eq!(engine.health().active_leases, 0);

    gem_srv.abort();
}

#[tokio::test]
async fn codex_files_and_realtime_abi2_security_isolation_stickiness_and_ws_relay_e2e() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, DrainStats,
        InflightMeta, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow,
        VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CodexUdsClient, CragUdsClient,
        FailoverRunner, PriceCatalog,
    };
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UnixListener};

    struct AllowAll;
    impl CragLicenseVerifier for AllowAll {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }
    struct DummySink;
    #[async_trait]
    impl LogSink for DummySink {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct MultiTenantAuth {
        active_conc: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AuthStore for MultiTenantAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            match raw_key {
                "sk-tenant-a" => Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_tenant_a"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    tier_policy: Some(json!({"group_type": "openai"})),
                    max_concurrency: Some(8),
                    ..Default::default()
                })),
                "sk-tenant-b" => Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_tenant_b"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    tier_policy: Some(json!({"group_type": "openai"})),
                    max_concurrency: Some(8),
                    ..Default::default()
                })),
                "sk-gemini-only" => Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_gemini_only"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    tier_policy: Some(json!({"group_type": "gemini"})),
                    max_concurrency: Some(8),
                    ..Default::default()
                })),
                _ => Ok(None),
            }
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _limit: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            self.active_conc.fetch_add(1, Ordering::SeqCst);
            let active_drop = Arc::clone(&self.active_conc);
            Ok(ConcurrencyPermit::new(
                key_id,
                "slot-e2e",
                Some(Box::new(move || {
                    active_drop.fetch_sub(1, Ordering::SeqCst);
                })),
            ))
        }
        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct TwoVmFleet {
        vms: Vec<Arc<VmRuntimeRecord>>,
        routing: Arc<RoutingSnapshot>,
    }
    impl FleetSnapshotStore for TwoVmFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing)
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.iter().find(|v| v.vm_id.as_str() == vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.clone()
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            std::fs::read_to_string(path)
                .map(Arc::from)
                .map_err(|e| StoreError::NotFound(e.to_string()))
        }
    }

    struct TmpGuard(PathBuf);
    impl Drop for TmpGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let tmp_root = PathBuf::from("/tmp").join(format!("e2e-cxfr-{short_id}"));
    let _tmp_guard = TmpGuard(tmp_root.clone());
    let run_dir = tmp_root.join("vms").join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let shared_sock = run_dir.join("codex-shared-kernel.sock");
    let _ = std::fs::remove_file(&shared_sock);
    std::fs::write(run_dir.join("codex-shared-kernel.token"), "e2e-tok-cx\n").unwrap();

    let advertise_caps = Arc::new(AtomicBool::new(false));
    let sideband_return_410 = Arc::new(AtomicBool::new(false));
    let file_upload_hits = Arc::new(AtomicUsize::new(0));
    let responses_accounts: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let responses_payloads: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let realtime_create_hits = Arc::new(AtomicUsize::new(0));
    let realtime_sideband_hits = Arc::new(AtomicUsize::new(0));
    let realtime_hangup_hits = Arc::new(AtomicUsize::new(0));
    let hangup_bound_accounts: Arc<std::sync::Mutex<Vec<(String, String)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    let uds_listener = UnixListener::bind(&shared_sock).unwrap();
    let srv_caps = Arc::clone(&advertise_caps);
    let srv_410 = Arc::clone(&sideband_return_410);
    let srv_fu = Arc::clone(&file_upload_hits);
    let srv_ra = Arc::clone(&responses_accounts);
    let srv_rp = Arc::clone(&responses_payloads);
    let srv_rc = Arc::clone(&realtime_create_hits);
    let srv_rs = Arc::clone(&realtime_sideband_hits);
    let srv_rh = Arc::clone(&realtime_hangup_hits);
    let srv_ha = Arc::clone(&hangup_bound_accounts);

    let kernel_srv = tokio::spawn(async move {
        use hyper::body::Incoming;
        use hyper::server::conn::http1 as srv_http1;
        use hyper::service::service_fn;
        use std::convert::Infallible;

        while let Ok((stream, _)) = uds_listener.accept().await {
            let caps = Arc::clone(&srv_caps);
            let r410 = Arc::clone(&srv_410);
            let fu = Arc::clone(&srv_fu);
            let ra = Arc::clone(&srv_ra);
            let rp = Arc::clone(&srv_rp);
            let rc = Arc::clone(&srv_rc);
            let rs = Arc::clone(&srv_rs);
            let rh = Arc::clone(&srv_rh);
            let ha = Arc::clone(&srv_ha);

            tokio::spawn(async move {
                let svc = service_fn(move |mut req: http::Request<Incoming>| {
                    let caps = Arc::clone(&caps);
                    let r410 = Arc::clone(&r410);
                    let fu = Arc::clone(&fu);
                    let ra = Arc::clone(&ra);
                    let rp = Arc::clone(&rp);
                    let rc = Arc::clone(&rc);
                    let rs = Arc::clone(&rs);
                    let rh = Arc::clone(&rh);
                    let ha = Arc::clone(&ha);

                    async move {
                        let path = req.uri().path().to_owned();
                        let query = req.uri().query().unwrap_or("").to_owned();
                        if req.method() == http::Method::GET && path == "/internal/v1/describe" {
                            let cap_list = if caps.load(Ordering::SeqCst) {
                                json!(["responses", "files_upload", "realtime_calls"])
                            } else {
                                json!(["responses"])
                            };
                            let body = json!({
                                "abi": 2,
                                "kernel": "kin-codex-kernel",
                                "capabilities": cap_list
                            })
                            .to_string();
                            return Ok::<_, Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }
                        if req.method() == http::Method::GET && path == "/internal/v1/accounts" {
                            let body = json!({
                                "accounts": [
                                    {"ref": "vm-codex-a", "env_generation": 2, "binding_generation": 101},
                                    {"ref": "vm-codex-b", "env_generation": 3, "binding_generation": 202}
                                ]
                            })
                            .to_string();
                            return Ok(http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from(body)))
                                .unwrap());
                        }
                        if req.method() == http::Method::POST && path.ends_with("/files") {
                            let n = fu.fetch_add(1, Ordering::SeqCst) + 1;
                            let acct = req
                                .headers()
                                .get("x-kin-account-ref")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let fname = req
                                .headers()
                                .get("x-kin-file-name")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("clip.wav")
                                .to_owned();
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let fid = format!("file_audio_{n}");
                            let body = json!({
                                "file_id": fid,
                                "uri": format!("sediment://{fid}"),
                                "download_url": format!("https://example.invalid/dl/{fid}"),
                                "file_name": fname,
                                "file_size_bytes": raw.len(),
                                "mime_type": "audio/wav",
                                "uploaded_account": acct
                            })
                            .to_string();
                            return Ok(http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .header("x-kin-upstream-sent", "1")
                                .body(http_body_util::Full::new(Bytes::from(body)))
                                .unwrap());
                        }
                        if req.method() == http::Method::POST
                            && path == "/internal/v1/codex/responses"
                        {
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let acct = parsed["account"]["ref"].as_str().unwrap_or("").to_owned();
                            ra.lock().unwrap().push(acct);
                            rp.lock().unwrap().push(parsed);
                            let sse = concat!(
                                "event: response.created\n",
                                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
                                "event: response.output_text.delta\n",
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"audio-ok\"}\n\n",
                                "event: response.completed\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"audio-ok\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}\n\n"
                            );
                            return Ok(http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("x-kin-upstream-sent", "1")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    sse.as_bytes(),
                                )))
                                .unwrap());
                        }
                        if req.method() == http::Method::POST && path.ends_with("/realtime/calls") {
                            let n = rc.fetch_add(1, Ordering::SeqCst) + 1;
                            assert_eq!(query, "intent=quicksilver&architecture=avas");
                            let cid = format!("rtc_e2e_{n}");
                            return Ok(http::Response::builder()
                                .status(StatusCode::CREATED)
                                .header("content-type", "application/sdp")
                                .header("location", format!("/v1/realtime/calls/{cid}"))
                                .header("x-kin-realtime-call-id", cid)
                                .header("x-kin-upstream-sent", "1")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    b"v=0\r\ns=codex-answer\r\n",
                                )))
                                .unwrap());
                        }
                        if req.method() == http::Method::GET && path.ends_with("/sideband") {
                            rs.fetch_add(1, Ordering::SeqCst);
                            if r410.load(Ordering::SeqCst) {
                                return Ok(http::Response::builder()
                                    .status(StatusCode::GONE)
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        br#"{"error":{"code":"call_gone","message":"expired upstream"}}"#,
                                    )))
                                    .unwrap());
                            }
                            let on_upg = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                if let Ok(upgraded) = on_upg.await {
                                    let mut io = hyper_util::rt::TokioIo::new(upgraded);
                                    // Echo raw WebSocket frames back until EOF.
                                    let mut buf = [0u8; 512];
                                    while let Ok(n) = io.read(&mut buf).await {
                                        if n == 0 {
                                            break;
                                        }
                                        if io.write_all(&buf[..n]).await.is_err() {
                                            break;
                                        }
                                        let _ = io.flush().await;
                                    }
                                }
                            });
                            return Ok(http::Response::builder()
                                .status(StatusCode::SWITCHING_PROTOCOLS)
                                .header("upgrade", "websocket")
                                .header("connection", "Upgrade")
                                .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                                .body(http_body_util::Full::new(Bytes::new()))
                                .unwrap());
                        }
                        if req.method() == http::Method::POST && path.ends_with("/hangup") {
                            rh.fetch_add(1, Ordering::SeqCst);
                            let acct = req
                                .headers()
                                .get("x-kin-account-ref")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let bg = req
                                .headers()
                                .get("x-kin-binding-generation")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            ha.lock().unwrap().push((acct, bg));
                            return Ok(http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    br#"{"ok":true,"hung_up":true}"#,
                                )))
                                .unwrap());
                        }
                        Ok(http::Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(http_body_util::Full::new(Bytes::new()))
                            .unwrap())
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                    .with_upgrades()
                    .await;
            });
        }
    });

    let active_conc = Arc::new(AtomicUsize::new(0));
    let auth: Arc<dyn AuthStore> = Arc::new(MultiTenantAuth {
        active_conc: Arc::clone(&active_conc),
    });
    let vm_a = Arc::new(VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-codex-a"),
        node_key: CompactString::const_new("codex_vm:vm-codex-a"),
        status: CompactString::const_new("running"),
        dataplane: CompactString::const_new("crag"),
        account_id: Some(CompactString::const_new("acct-codex-a")),
        schedulable: true,
        proxy_ready: true,
        ..Default::default()
    });
    let vm_b = Arc::new(VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-codex-b"),
        node_key: CompactString::const_new("codex_vm:vm-codex-b"),
        status: CompactString::const_new("running"),
        dataplane: CompactString::const_new("crag"),
        account_id: Some(CompactString::const_new("acct-codex-b")),
        schedulable: true,
        proxy_ready: true,
        ..Default::default()
    });
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(TwoVmFleet {
        vms: vec![vm_a, vm_b],
        routing: Arc::new(RoutingSnapshot::default()),
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    // Give vm-codex-a higher weight initially so upload lands on vm-codex-a, then swap weights to
    // prove follow-up `/v1/responses` with `file_id` STILL pins back to vm-codex-a!
    let apply_cfg = |ver: u64, tier_a: u16, tier_b: u16| {
        let make_node = |id: &'static str, nk: &'static str, tier: u16| BackendNodeConfig {
            node_key: CompactString::const_new(nk),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new(id),
            provider: Provider::Openai,
            protocol: None,
            owner_id: None,
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: tier,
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
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-cxfr-e2e"),
            role: Role::Leader,
            config_version: Some(ver),
            config_snapshot: ConfigSnapshot {
                config_version: ver,
                nodes: vec![
                    make_node("vm-codex-a", "codex_vm:vm-codex-a", tier_a),
                    make_node("vm-codex-b", "codex_vm:vm-codex-b", tier_b),
                ],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![
                        PoolMemberConfig {
                            node_key: CompactString::const_new("codex_vm:vm-codex-a"),
                            node_type: NodeType::CodexVm,
                            node_id: CompactString::const_new("vm-codex-a"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(tier_a),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 1,
                        },
                        PoolMemberConfig {
                            node_key: CompactString::const_new("codex_vm:vm-codex-b"),
                            node_type: NodeType::CodexVm,
                            node_id: CompactString::const_new("vm-codex-b"),
                            enabled: true,
                            member_role: MemberRole::Active,
                            weight_tier_override: Some(tier_b),
                            sub_weight_override: None,
                            prompt_mask_override: None,
                            member_order: 2,
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
    };
    apply_cfg(1, 100, 1);

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag = Arc::new(CragUdsClient::new(
        tmp_root.clone(),
        Arc::clone(&fleet),
        Arc::new(AllowAll),
    ));
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp_root.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let log_sink: Arc<dyn LogSink> = Arc::new(DummySink);
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth),
            Arc::clone(&fleet),
            Arc::clone(&log_sink),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag),
            api_direct,
        )
        .with_codex_client(Arc::clone(&codex_client)),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover: Arc::clone(&failover),
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let app = build_gateway_router(
        GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            DataplaneMode::All,
            "127.0.0.1:1",
            Some(dp),
        )
        .with_dataplane_platforms(DataplanePlatforms::all()),
    );

    // A) Pre-body auth & key scope guards
    let unauth_files = app
        .clone()
        .oneshot(
            Request::post("/v1/files")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header("x-kin-file-name", "a.wav")
                .body(Body::from("RIFF"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_files.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(file_upload_hits.load(Ordering::SeqCst), 0);

    let wrong_group_files = app
        .clone()
        .oneshot(
            Request::post("/v1/files")
                .header("x-api-key", "sk-gemini-only")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header("x-kin-file-name", "a.wav")
                .body(Body::from("RIFF"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_group_files.status(), StatusCode::FORBIDDEN);
    assert_eq!(file_upload_hits.load(Ordering::SeqCst), 0);

    // B) Missing kernel capability -> 501 `codex_kernel_capability_unsupported` (zero /files or /realtime hits)
    let (st_cap_f, _, body_cap_f) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/files")
                    .header("x-api-key", "sk-tenant-a")
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header("x-kin-file-name", "a.wav")
                    .body(Body::from("RIFF"))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_cap_f, StatusCode::NOT_IMPLEMENTED, "{body_cap_f}");
    assert_eq!(
        body_cap_f["error"]["code"],
        "codex_kernel_capability_unsupported"
    );
    assert_eq!(file_upload_hits.load(Ordering::SeqCst), 0);

    let (st_cap_rt, _, body_cap_rt) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/realtime/calls?intent=quicksilver&architecture=avas")
                    .header("x-api-key", "sk-tenant-a")
                    .header(header::CONTENT_TYPE, "application/sdp")
                    .body(Body::from("v=0\r\n"))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_cap_rt, StatusCode::NOT_IMPLEMENTED, "{body_cap_rt}");
    assert_eq!(realtime_create_hits.load(Ordering::SeqCst), 0);

    // C) Enable capabilities -> Security Premise 1: upload via multipart, reject cross-tenant file_id,
    //    pin same-tenant `/v1/responses` back to uploading account even after weight flip!
    advertise_caps.store(true, Ordering::SeqCst);
    codex_client.invalidate_capability_cache();

    let mp_body = concat!(
        "--e2eboundary\r\n",
        "Content-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\n",
        "Content-Type: audio/wav\r\n\r\n",
        "RIFFxxxxWAVEfmt ",
        "\r\n--e2eboundary\r\n",
        "Content-Disposition: form-data; name=\"purpose\"\r\n\r\n",
        "user_data\r\n",
        "--e2eboundary--\r\n"
    );
    let (st_up, _, body_up) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/files")
                    .header("x-api-key", "sk-tenant-a")
                    .header(
                        header::CONTENT_TYPE,
                        "multipart/form-data; boundary=e2eboundary",
                    )
                    .body(Body::from(mp_body))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_up, StatusCode::OK, "{body_up}");
    assert_eq!(body_up["file_id"], "file_audio_1");
    assert_eq!(body_up["id"], "file_audio_1");
    assert_eq!(body_up["object"], "file");
    assert_eq!(body_up["uploaded_account"], "vm-codex-a");

    // Flip weights so vm-codex-b dominates normal scheduling (tier 100 vs 1).
    apply_cfg(2, 1, 100);

    // Cross-tenant reference on `/v1/responses` AND `/v1/chat/completions` -> 403, ZERO upstream calls!
    let (st_xresp, _, body_xresp) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/responses")
                    .header("x-api-key", "sk-tenant-b")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gpt-5.4",
                            "stream": false,
                            "input": [{"role": "user", "content": [
                                {"type": "input_audio", "file_id": "file_audio_1"}
                            ]}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_xresp, StatusCode::FORBIDDEN, "{body_xresp}");
    assert_eq!(body_xresp["error"]["code"], "file_access_denied");

    let (st_xchat, _, body_xchat) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/chat/completions")
                    .header("x-api-key", "sk-tenant-b")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gpt-5.4",
                            "stream": false,
                            "messages": [{"role": "user", "content": [
                                {"type": "file", "file": {"file_id": "sediment://file_audio_1", "filename": "speech.wav"}}
                            ]}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_xchat, StatusCode::FORBIDDEN, "{body_xchat}");
    assert_eq!(body_xchat["error"]["code"], "file_access_denied");
    assert!(
        responses_accounts.lock().unwrap().is_empty(),
        "cross-tenant file_id must never dispatch upstream"
    );

    // Same-tenant `/v1/responses` with `file_id` MUST pin back to `vm-codex-a` (not `vm-codex-b`)!
    let (st_ok_resp, _, body_ok_resp) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/responses")
                    .header("x-api-key", "sk-tenant-a")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gpt-5.4",
                            "stream": false,
                            "input": [{"role": "user", "content": [
                                {"type": "input_audio", "file_id": "file_audio_1"}
                            ]}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_ok_resp, StatusCode::OK, "{body_ok_resp}");
    assert_eq!(
        responses_accounts.lock().unwrap().as_slice(),
        &["vm-codex-a".to_owned()]
    );
    let sent_payload = responses_payloads.lock().unwrap()[0].clone();
    assert_eq!(
        sent_payload["body"]["input"][0]["content"][0],
        json!({"type": "input_audio", "file_id": "file_audio_1"})
    );

    // Same-tenant `/v1/chat/completions` with `file_id` MUST also pin back to `vm-codex-a` and
    // render Codex `input_audio` with `file_id`!
    let (st_ok_chat, _, body_ok_chat) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/chat/completions")
                    .header("x-api-key", "sk-tenant-a")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gpt-5.4",
                            "stream": false,
                            "messages": [{"role": "user", "content": [
                                {"type": "file", "file": {"file_id": "file_audio_1", "filename": "speech.wav"}}
                            ]}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_ok_chat, StatusCode::OK, "{body_ok_chat}");
    assert_eq!(
        responses_accounts.lock().unwrap().as_slice(),
        &["vm-codex-a".to_owned(), "vm-codex-a".to_owned()]
    );
    let sent_chat_payload = responses_payloads.lock().unwrap()[1].clone();
    assert_eq!(
        sent_chat_payload["body"]["input"][0]["content"][0],
        json!({"type": "input_audio", "file_id": "file_audio_1"})
    );

    // D) Security Premise 2: Realtime call create + plain GET 426 + cross-tenant sideband/hangup
    //    rejection + real TCP WebSocket bidirectional relay + 410 & hangup cleanup!
    let plain_get_rt = app
        .clone()
        .oneshot(
            Request::get("/v1/realtime?call_id=rtc_e2e_1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(plain_get_rt.status(), StatusCode::UPGRADE_REQUIRED);

    let create_resp = app
        .clone()
        .oneshot(
            Request::post("/v1/realtime/calls?intent=quicksilver&architecture=avas")
                .header("x-api-key", "sk-tenant-a")
                .header(header::CONTENT_TYPE, "application/sdp")
                .body(Body::from("v=0\r\ns=offer\r\n"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    assert_eq!(
        create_resp.headers().get("x-kin-realtime-call-id").unwrap(),
        "rtc_e2e_1"
    );
    assert_eq!(
        create_resp.headers().get(header::LOCATION).unwrap(),
        "/v1/realtime/calls/rtc_e2e_1"
    );

    // Cross-tenant hangup -> 403, ZERO kernel hits!
    let (st_xhang, _, body_xhang) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/realtime/calls/rtc_e2e_1/hangup")
                    .header("x-api-key", "sk-tenant-b")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_xhang, StatusCode::FORBIDDEN, "{body_xhang}");
    assert_eq!(body_xhang["error"]["code"], "realtime_call_forbidden");
    assert_eq!(realtime_hangup_hits.load(Ordering::SeqCst), 0);

    // Cross-tenant sideband WS -> 403, ZERO kernel hits!
    let (st_xsb, _, body_xsb) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::get("/v1/realtime?call_id=rtc_e2e_1")
                    .header("x-api-key", "sk-tenant-b")
                    .header(header::UPGRADE, "websocket")
                    .header(header::CONNECTION, "Upgrade")
                    .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                    .header(header::SEC_WEBSOCKET_VERSION, "13")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_xsb, StatusCode::FORBIDDEN, "{body_xsb}");
    assert_eq!(body_xsb["error"]["code"], "realtime_call_forbidden");
    assert_eq!(realtime_sideband_hits.load(Ordering::SeqCst), 0);

    // Real TCP server for full bidirectional WebSocket relay over `/v1/realtime?call_id=rtc_e2e_1`
    let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = tcp_listener.local_addr().unwrap();
    let app_srv = app.clone();
    let gw_task = tokio::spawn(async move {
        let _ = axum::serve(tcp_listener, app_srv).await;
    });

    {
        let mut sock = TcpStream::connect(gw_addr).await.unwrap();
        let req_raw = concat!(
            "GET /v1/realtime?call_id=rtc_e2e_1 HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Authorization: Bearer sk-tenant-a\r\n",
            "Connection: Upgrade\r\n",
            "Upgrade: websocket\r\n",
            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
            "Sec-WebSocket-Version: 13\r\n\r\n"
        );
        sock.write_all(req_raw.as_bytes()).await.unwrap();
        let mut hdr_buf = Vec::new();
        let mut b = [0u8; 1];
        while !hdr_buf.ends_with(b"\r\n\r\n") {
            sock.read_exact(&mut b).await.unwrap();
            hdr_buf.push(b[0]);
        }
        let hdr_str = String::from_utf8_lossy(&hdr_buf);
        assert!(
            hdr_str.starts_with("HTTP/1.1 101"),
            "expected 101 Switching Protocols, got: {hdr_str}"
        );
        // Send raw Text frame bytes + Binary frame bytes + Ping frame bytes and verify exact echo!
        let text_frame: &[u8] = &[0x81, 0x05, b'h', b'e', b'l', b'l', b'o'];
        sock.write_all(text_frame).await.unwrap();
        let mut echoed = vec![0u8; text_frame.len()];
        sock.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, text_frame);

        let bin_frame: &[u8] = &[0x82, 0x03, 0xDE, 0xAD, 0xBE];
        sock.write_all(bin_frame).await.unwrap();
        let mut echoed_bin = vec![0u8; bin_frame.len()];
        sock.read_exact(&mut echoed_bin).await.unwrap();
        assert_eq!(echoed_bin, bin_frame);

        let ping_frame: &[u8] = &[0x89, 0x02, b'o', b'k'];
        sock.write_all(ping_frame).await.unwrap();
        let mut echoed_ping = vec![0u8; ping_frame.len()];
        sock.read_exact(&mut echoed_ping).await.unwrap();
        assert_eq!(echoed_ping, ping_frame);
    }
    // After TCP close, concurrency permit must be released promptly!
    for _ in 0..40 {
        if active_conc.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        active_conc.load(Ordering::SeqCst),
        0,
        "WS disconnect must release key concurrency permit"
    );

    // Upstream 410 on sideband MUST immediately evict `rtc_e2e_1` from registry!
    sideband_return_410.store(true, Ordering::SeqCst);
    let gone_sb = app
        .clone()
        .oneshot(
            Request::get("/v1/realtime/calls/rtc_e2e_1")
                .header("x-api-key", "sk-tenant-a")
                .header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "Upgrade")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gone_sb.status(), StatusCode::GONE);
    let hang_after_410 = app
        .clone()
        .oneshot(
            Request::post("/v1/realtime/calls/rtc_e2e_1/hangup")
                .header("x-api-key", "sk-tenant-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hang_after_410.status(), StatusCode::NOT_FOUND);
    assert_eq!(realtime_hangup_hits.load(Ordering::SeqCst), 0);

    // Create second call -> hangup succeeds with bound account & binding_generation -> clears registry!
    let create2 = app
        .clone()
        .oneshot(
            Request::post("/v1/realtime/calls?intent=quicksilver&architecture=avas")
                .header("x-api-key", "sk-tenant-a")
                .header(header::CONTENT_TYPE, "application/sdp")
                .body(Body::from("v=0\r\ns=offer2\r\n"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create2.status(), StatusCode::CREATED);
    assert_eq!(
        create2.headers().get("x-kin-realtime-call-id").unwrap(),
        "rtc_e2e_2"
    );
    let hang_ok = app
        .clone()
        .oneshot(
            Request::post("/v1/realtime/calls/rtc_e2e_2/hangup")
                .header("x-api-key", "sk-tenant-a")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hang_ok.status(), StatusCode::OK);
    assert_eq!(realtime_hangup_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        hangup_bound_accounts.lock().unwrap().as_slice(),
        &[("vm-codex-b".to_owned(), "202".to_owned())]
    );
    // Repeat hangup -> already evicted, returns 404 with zero additional kernel hits!
    let hang_again = app
        .oneshot(
            Request::post("/v1/realtime/calls/rtc_e2e_2/hangup")
                .header("x-api-key", "sk-tenant-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hang_again.status(), StatusCode::NOT_FOUND);
    assert_eq!(realtime_hangup_hits.load(Ordering::SeqCst), 1);

    gw_task.abort();
    kernel_srv.abort();
}

#[cfg(unix)]
async fn rfc6455_write_masked_binary(stream: &mut tokio::net::TcpStream, payload: &[u8]) {
    use tokio::io::AsyncWriteExt;
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.push(0x82); // FIN + Binary opcode
    assert!(payload.len() <= 125);
    frame.push(0x80 | (payload.len() as u8));
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream
        .write_all(&frame)
        .await
        .expect("write binary ws frame");
}

#[cfg(unix)]
async fn rfc6455_read_server_close_code(stream: &mut tokio::net::TcpStream) -> u16 {
    use tokio::io::AsyncReadExt;
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.expect("read ws hdr");
        let opcode = hdr[0] & 0x0f;
        let len = (hdr[1] & 0x7f) as usize;
        let actual_len = if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.unwrap();
            u16::from_be_bytes(ext) as usize
        } else {
            len
        };
        let mut payload = vec![0u8; actual_len];
        if actual_len > 0 {
            stream.read_exact(&mut payload).await.unwrap();
        }
        if opcode == 0x8 {
            assert!(payload.len() >= 2, "close frame missing status code");
            return u16::from_be_bytes([payload[0], payload[1]]);
        }
    }
}

#[cfg(unix)]
async fn open_raw_responses_ws(
    ws_state: GatewayHttpState,
    raw_key: &str,
) -> (tokio::task::JoinHandle<()>, tokio::net::TcpStream) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let ws_app = build_gateway_router(ws_state);
    let gw_task = tokio::spawn(async move {
        axum::serve(gw_listener, ws_app).await.unwrap();
    });
    let mut tcp = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
    let upgrade_req = format!(
        "GET /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {raw_key}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    tcp.write_all(upgrade_req.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(&mut tcp);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 101"),
        "expected 101 upgrade, got {status_line}"
    );
    let mut lines = reader.lines();
    while !lines.next_line().await.unwrap().unwrap().is_empty() {}
    (gw_task, tcp)
}

#[cfg(unix)]
#[tokio::test]
async fn responses_ws_contract_binary_1003_queue_32_interrupt_and_replay_without_postgres() {
    use axum::routing::post;
    use gateway_bin::DataplanePlatforms;
    use gateway_store::{AuthStoreConfig, GatewayAuthStore};
    use hyper_util::rt::TokioIo;
    use std::sync::Mutex;

    let tmp = TempDir::new("ws-contract-nopg");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let routing_path = tmp.path.join("routing.json");
    fs::write(&routing_path, r#"{"websocket":{"enabled":true}}"#).unwrap();

    // Mock UDS Codex kernel: normal turns complete immediately, turns with "HOLD_STREAM" hold
    // open so we can exercise mid-stream `response.interrupt` cancellation and queue overflow (32).
    let codex_sock = run_dir.join("codex-kernel.sock");
    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured_bodies);
    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();
    let codex_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/codex/responses",
            post(move |body: Bytes| {
                let cap = Arc::clone(&cap_srv);
                async move {
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let raw_str = v.to_string();
                    let n = {
                        let mut g = cap.lock().unwrap();
                        g.push(v);
                        g.len()
                    };
                    if raw_str.contains("HOLD_STREAM") {
                        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                        tokio::spawn(async move {
                            let first = format!(
                                concat!(
                                    "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_hold_{n}\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}}}\n\n",
                                    "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"holding...\"}}\n\n",
                                ),
                                n = n
                            );
                            let _ = tx.send(Ok(Bytes::from(first))).await;
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        });
                        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
                            rx.recv().await.map(|item| (item, rx))
                        });
                        return (
                            StatusCode::OK,
                            [(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("text/event-stream"),
                            )],
                            Body::from_stream(body_stream),
                        );
                    }
                    let sse = format!(
                        concat!(
                            "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_c_{n}\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}}}\n\n",
                            "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"Reply {n}\"}}\n\n",
                            "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_c_{n}\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Reply {n}\"}}]}}],\"usage\":{{\"input_tokens\":5,\"output_tokens\":3}}}}}}\n\n",
                        ),
                        n = n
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

    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir,
        routing_file: routing_path,
        database_url: Some("postgresql://test@127.0.0.1:1/test?sslmode=disable".to_owned()),
        pg_connect_timeout_ms: 500,
        manage_node: false,
        ..Default::default()
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-ws-contract"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("codex_vm:cvm1"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("cvm1"),
                provider: Provider::Openai,
                protocol: None,
                owner_id: None,
                plan_tier: Some(CompactString::const_new("plus")),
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
            }],
            pools: vec![PoolConfig {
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
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let mut wired = WiredGatewayRuntime::open(&cfg, engine).await.unwrap();
    wired.stop_background_jobs();
    let raw_key = uuid::Uuid::new_v4().to_string();
    let mut dp = wired.dataplane.clone();
    dp.auth_store = GatewayAuthStore::new(
        wired.store.db.clone(),
        Arc::clone(&wired.store.cache),
        AuthStoreConfig {
            master_api_key: Some(raw_key.clone()),
            ..Default::default()
        },
    );
    let ws_state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(dp),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());

    // 1. Binary frame -> Close Code 1003
    {
        let (gw_task, mut tcp) = open_raw_responses_ws(ws_state.clone(), &raw_key).await;
        rfc6455_write_masked_binary(&mut tcp, &[0xde, 0xad, 0xbe, 0xef]).await;
        let code = tokio::time::timeout(
            Duration::from_secs(3),
            rfc6455_read_server_close_code(&mut tcp),
        )
        .await
        .expect("timed out waiting for 1003 close");
        assert_eq!(code, 1003);
        gw_task.abort();
    }

    // 2. Protocol validation errors (`type != response.create`, `stream: false`), implicit multi-turn
    //    `WsConnectionReplay` without `previous_response_id`, unknown `previous_response_id`, and
    //    mid-stream `response.interrupt` -> `response.interrupt.accepted`!
    {
        let (gw_task, mut tcp) = open_raw_responses_ws(ws_state.clone(), &raw_key).await;

        rfc6455_write_masked_text(&mut tcp, r#"{"type":"response.bogus","model":"gpt-5.4"}"#).await;
        let e1: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
        assert_eq!(e1["type"], "error");
        assert_eq!(e1["status"], 400);
        assert_eq!(e1["error"]["code"], "invalid_value");

        rfc6455_write_masked_text(
            &mut tcp,
            r#"{"type":"response.create","model":"gpt-5.4","stream":false,"input":"hi"}"#,
        )
        .await;
        let e2: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
        assert_eq!(e2["type"], "error");
        assert_eq!(e2["status"], 400);
        assert_eq!(e2["error"]["code"], "websocket_stream_false");

        // Turn 1 completes
        rfc6455_write_masked_text(
            &mut tcp,
            r#"{"type":"response.create","model":"gpt-5.4","instructions":"Stay brief","input":"First turn question"}"#,
        )
        .await;
        loop {
            let v: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
            if v["type"] == "response.completed" {
                break;
            }
        }

        // Turn 2 WITHOUT `previous_response_id` auto-chains Turn 1 + Reply 1 + instructions
        rfc6455_write_masked_text(
            &mut tcp,
            r#"{"type":"response.create","model":"gpt-5.4","input":"Second turn followup"}"#,
        )
        .await;
        loop {
            let v: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
            if v["type"] == "response.completed" {
                break;
            }
        }
        {
            let bodies = captured_bodies.lock().unwrap();
            assert_eq!(bodies.len(), 2);
            let turn2_str = bodies[1].to_string();
            assert!(
                turn2_str.contains("First turn question")
                    && turn2_str.contains("Reply 1")
                    && turn2_str.contains("Second turn followup")
                    && turn2_str.contains("Stay brief"),
                "Turn 2 implicit connection replay missing prior history: {turn2_str}"
            );
        }

        // Unknown explicit `previous_response_id` -> 400 `previous_response_not_found`
        rfc6455_write_masked_text(
            &mut tcp,
            r#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_unknown_xyz","input":"hi"}"#,
        )
        .await;
        let e3: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
        assert_eq!(e3["type"], "error");
        assert_eq!(e3["status"], 400);
        assert_eq!(e3["error"]["code"], "previous_response_not_found");

        // Mid-stream `response.interrupt` cancels held stream and emits `response.interrupt.accepted`
        rfc6455_write_masked_text(
            &mut tcp,
            r#"{"type":"response.create","model":"gpt-5.4","input":"HOLD_STREAM please"}"#,
        )
        .await;
        let created: Value =
            serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
        assert_eq!(created["type"], "response.created");
        let active_id = created["response"]["id"].as_str().unwrap().to_owned();
        rfc6455_write_masked_text(
            &mut tcp,
            &json!({ "type": "response.interrupt", "response_id": active_id }).to_string(),
        )
        .await;
        let ack: Value = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let v: Value =
                    serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
                if v["type"] == "response.interrupt.accepted" {
                    return v;
                }
            }
        })
        .await
        .expect("timed out waiting for response.interrupt.accepted");
        assert_eq!(ack["type"], "response.interrupt.accepted");
        assert_eq!(ack["response_id"], active_id);

        gw_task.abort();
    }

    // 3. Queue limit 32: hold Turn 1 open, send 33 more `response.create` -> `websocket_queue_full` + Close 1008
    {
        let (gw_task, mut tcp) = open_raw_responses_ws(ws_state.clone(), &raw_key).await;
        rfc6455_write_masked_text(
            &mut tcp,
            r#"{"type":"response.create","model":"gpt-5.4","input":"HOLD_STREAM queue test"}"#,
        )
        .await;
        let first: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
        assert_eq!(first["type"], "response.created");
        for i in 0..33 {
            let msg =
                format!(r#"{{"type":"response.create","model":"gpt-5.4","input":"queued {i}"}}"#);
            rfc6455_write_masked_text(&mut tcp, &msg).await;
        }
        let qerr: Value = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let v: Value =
                    serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
                if v["type"] == "error" {
                    return v;
                }
            }
        })
        .await
        .expect("timed out waiting for websocket_queue_full");
        assert_eq!(qerr["type"], "error");
        assert_eq!(qerr["status"], 400);
        assert_eq!(qerr["error"]["code"], "websocket_queue_full");
        let close_code = tokio::time::timeout(
            Duration::from_secs(3),
            rfc6455_read_server_close_code(&mut tcp),
        )
        .await
        .expect("timed out waiting for 1008 close");
        assert_eq!(close_code, 1008);
        gw_task.abort();
    }

    codex_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn image_model_bridge_chat_and_responses_json_sse_and_quota_headers_without_postgres() {
    use axum::routing::post;
    use gateway_bin::DataplanePlatforms;
    use gateway_store::{AuthStoreConfig, GatewayAuthStore};
    use hyper_util::rt::TokioIo;
    use std::sync::Mutex;

    let tmp = TempDir::new("img-bridge-nopg");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let routing_path = tmp.path.join("routing.json");
    fs::write(&routing_path, r#"{"codex":{"enabled":true}}"#).unwrap();

    let codex_sock = run_dir.join("codex-kernel.sock");
    let recorded_ops: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let ops_srv = Arc::clone(&recorded_ops);
    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();
    let codex_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/accounts/{acct}/ops/{op}",
            post(
                move |axum::extract::Path((_acct, op)): axum::extract::Path<(String, String)>,
                      body: Bytes| {
                    let ops = Arc::clone(&ops_srv);
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        ops.lock().unwrap().push((op, v));
                    let resp_body = json!({
                        "created": 1_700_000_000,
                        "output_format": "png",
                        "size": "1024x1024",
                        "data": [{ "b64_json": "iVBORw0KGgo=", "revised_prompt": "a vivid fox" }],
                        "usage": { "input_tokens": 10, "output_tokens": 120, "total_tokens": 130 }
                    });
                    (
                        StatusCode::OK,
                        [
                            (
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/json"),
                            ),
                            (
                                header::HeaderName::from_static("x-image-gen-primary-used-percent"),
                                HeaderValue::from_static("37"),
                            ),
                        ],
                        Body::from(resp_body.to_string()),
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

    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir,
        routing_file: routing_path,
        database_url: Some("postgresql://test@127.0.0.1:1/test?sslmode=disable".to_owned()),
        pg_connect_timeout_ms: 500,
        manage_node: false,
        ..Default::default()
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-img-bridge"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("codex_vm:cvm1"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("cvm1"),
                provider: Provider::Openai,
                protocol: None,
                owner_id: None,
                plan_tier: Some(CompactString::const_new("plus")),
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
            }],
            pools: vec![PoolConfig {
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
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let mut wired = WiredGatewayRuntime::open(&cfg, engine).await.unwrap();
    wired.stop_background_jobs();
    let raw_key = uuid::Uuid::new_v4().to_string();
    let mut dp = wired.dataplane.clone();
    dp.auth_store = GatewayAuthStore::new(
        wired.store.db.clone(),
        Arc::clone(&wired.store.cache),
        AuthStoreConfig {
            master_api_key: Some(raw_key.clone()),
            ..Default::default()
        },
    );
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(dp),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());
    let app = build_gateway_router(state);

    // 1. Chat Completions non-streaming generation
    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-image-2","messages":[{"role":"user","content":"paint a fox"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    assert_eq!(
        chat_resp
            .headers()
            .get("x-image-gen-primary-used-percent")
            .unwrap(),
        "37"
    );
    let chat_body: Value =
        serde_json::from_slice(&chat_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(chat_body["object"], "chat.completion");
    assert!(
        chat_body["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .contains("![image 1](data:image/png;base64,iVBORw0KGgo=)")
    );
    assert_eq!(chat_body["usage"]["prompt_tokens"], 10);
    assert_eq!(chat_body["usage"]["completion_tokens"], 120);

    // 2. Responses SSE edit with `input_image`
    let resp_sse_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-image-2","stream":true,"input":[{"role":"user","content":[{"type":"input_text","text":"make it blue"},{"type":"input_image","image_url":"data:image/png;base64,AAA"}]}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_sse_res.status(), StatusCode::OK);
    assert_eq!(
        resp_sse_res
            .headers()
            .get("x-image-gen-primary-used-percent")
            .unwrap(),
        "37"
    );
    let sse_text = String::from_utf8(
        resp_sse_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_text.contains("event: response.created\n"));
    assert!(sse_text.contains("event: response.image_generation_call.completed\n"));
    assert!(sse_text.contains("event: response.completed\n"));
    assert!(sse_text.contains("iVBORw0KGgo="));
    assert!(!sse_text.contains("[DONE]"));

    let ops = recorded_ops.lock().unwrap();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0].0, "images_generate");
    assert_eq!(ops[1].0, "images_edit");

    codex_task.abort();
}

#[tokio::test]
async fn ws_responses_cancel_forwards_upstream_terminal_usage_and_bills() {
    use axum::http::header::HeaderName;
    use gateway_bin::GatewayDataPlane;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, DrainStats,
        FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow, RequestDebugRow,
        RoutingSnapshot, StoreError, UsageLogRow, VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CodexUdsClient, CragUdsClient,
        FailoverConfig, FailoverRunner, PriceCatalog,
    };
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingWsAuth {
        raw_key: String,
        deltas: Mutex<Vec<BillingDelta>>,
    }
    #[async_trait::async_trait]
    impl AuthStore for RecordingWsAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            if raw_key == self.raw_key {
                Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak-ws-cancel"),
                    owner_id: Some(CompactString::const_new("user-ws-cancel")),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    rate_multiplier: 1.0,
                    ..ApiKeyAuthRecord::default()
                }))
            } else {
                Ok(None)
            }
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "slot-ws-cancel", None))
        }
        async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
            self.deltas.lock().unwrap().push(delta);
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingWsSink {
        usage_rows: Mutex<Vec<UsageLogRow>>,
    }
    #[async_trait::async_trait]
    impl LogSink for RecordingWsSink {
        fn enqueue_usage(&self, row: UsageLogRow) {
            self.usage_rows.lock().unwrap().push(row);
        }
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct StaticCodexFleet {
        vm: Arc<VmRuntimeRecord>,
        routing: Arc<RoutingSnapshot>,
    }
    impl FleetSnapshotStore for StaticCodexFleet {
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![Arc::clone(&self.vm)]
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            (self.vm.vm_id.as_str() == vm_id).then(|| Arc::clone(&self.vm))
        }
        fn list_api_endpoints(&self) -> Vec<Arc<gateway_store::ApiEndpointRecord>> {
            Vec::new()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
            None
        }
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing)
        }
        fn read_token_cached(&self, _: &std::path::Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::Database("unused".to_owned()))
        }
    }

    struct AllowLicense;
    impl CragLicenseVerifier for AllowLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &VmRuntimeRecord,
            _: i64,
        ) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    let tmp = TempDir::new("ws-cancel-billing");
    let run_dir = tmp.path.join("data/run");
    fs::create_dir_all(&run_dir).unwrap();
    let codex_sock = run_dir.join("codex-kernel.sock");

    let interrupts: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let interrupts_srv = Arc::clone(&interrupts);
    let active_turns: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_srv_resp = Arc::clone(&active_turns);
    let active_srv_int = Arc::clone(&active_turns);

    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();
    let codex_task = tokio::spawn(async move {
        let app = Router::new()
            .route(
                "/internal/v1/interrupt",
                post(move |body: Bytes| {
                    let interrupts = Arc::clone(&interrupts_srv);
                    let active = Arc::clone(&active_srv_int);
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let req_id = v["request_id"].as_str().unwrap_or_default().to_owned();
                        let resp_id = v["response_id"].as_str().unwrap_or_default().to_owned();
                        interrupts
                            .lock()
                            .unwrap()
                            .push((req_id.clone(), resp_id.clone()));
                        if let Some(tx) = active.lock().unwrap().remove(&req_id) {
                            let _ = tx.send(resp_id);
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::CONFLICT
                        }
                    }
                }),
            )
            .route(
                "/internal/v1/cancel",
                post(|| async { (StatusCode::OK, r#"{"ok":true,"cancelled":true}"#) }),
            )
            .route(
                "/internal/v1/codex/responses",
                post(move |body: Bytes| {
                    let active = Arc::clone(&active_srv_resp);
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let req_id = v["request_id"].as_str().unwrap_or_default().to_owned();
                        let raw_str = v.to_string();
                        let hang_on_interrupt = raw_str.contains("HANG_ON_INTERRUPT");
                        let (int_tx, int_rx) = tokio::sync::oneshot::channel::<String>();
                        active.lock().unwrap().insert(req_id, int_tx);

                        let (tx, rx) =
                            tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
                        tokio::spawn(async move {
                            let resp_id = if hang_on_interrupt {
                                "resp_ws_hang"
                            } else {
                                "resp_ws_cancel_ok"
                            };
                            let initial = format!(
                                concat!(
                                    "event: response\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"{id}\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}}}\n\n",
                                    "event: response\ndata: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"chunk-1 \"}}\n\n",
                                    "event: response\ndata: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"chunk-2\"}}\n\n",
                                ),
                                id = resp_id
                            );
                            if tx.send(Ok(Bytes::from(initial))).await.is_err() {
                                return;
                            }
                            if let Ok(int_resp_id) = int_rx.await {
                                if hang_on_interrupt {
                                    tokio::time::sleep(Duration::from_secs(30)).await;
                                    return;
                                }
                                let tail = format!(
                                    concat!(
                                        "event: response\ndata: {{\"type\":\"response.interrupt.accepted\",\"response_id\":\"{id}\"}}\n\n",
                                        "event: response\ndata: {{\"type\":\"response.incomplete\",\"response\":{{\"id\":\"{id}\",\"model\":\"gpt-5.4\",\"status\":\"incomplete\",\"incomplete_details\":{{\"reason\":\"interrupted\"}},\"output\":[],\"usage\":{{\"input_tokens\":120,\"input_tokens_details\":{{\"cached_tokens\":20}},\"output_tokens\":45,\"output_tokens_details\":{{\"reasoning_tokens\":10}},\"total_tokens\":165}}}}}}\n\n",
                                    ),
                                    id = int_resp_id
                                );
                                let _ = tx.send(Ok(Bytes::from(tail))).await;
                            }
                        });
                        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
                            rx.recv().await.map(|item| (item, rx))
                        });
                        (
                            StatusCode::OK,
                            [
                                (
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("text/event-stream"),
                                ),
                                (
                                    HeaderName::from_static("x-tap-interrupt"),
                                    HeaderValue::from_static("websocket"),
                                ),
                            ],
                            Body::from_stream(body_stream),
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

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-ws-cancel-billing"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("codex_vm:cvm-ws-1"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("cvm-ws-1"),
                provider: Provider::Openai,
                protocol: None,
                owner_id: None,
                plan_tier: Some(CompactString::const_new("plus")),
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("codex_vm:cvm-ws-1"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm-ws-1"),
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
        ..Default::default()
    });

    let raw_key = "sk-ws-cancel-billing".to_owned();
    let auth = Arc::new(RecordingWsAuth {
        raw_key: raw_key.clone(),
        deltas: Mutex::new(Vec::new()),
    });
    let auth_dyn: Arc<dyn AuthStore> = auth.clone();
    let sink = Arc::new(RecordingWsSink::default());
    let sink_dyn: Arc<dyn LogSink> = sink.clone();
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StaticCodexFleet {
        vm: Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("cvm-ws-1"),
            node_key: CompactString::const_new("codex_vm:cvm-ws-1"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("codex_uds"),
            kernel_socket: Some(codex_sock.clone()),
            schedulable: true,
            ..Default::default()
        }),
        routing: Arc::new(RoutingSnapshot {
            raw: json!({
                "websocket": { "enabled": true },
                "failover": { "cancel_drain_timeout_ms": 350 }
            }),
            ..Default::default()
        }),
    });
    let api_direct = Arc::new(ApiDirectClient::default());
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let crag_client = Arc::new(CragUdsClient::new(
        tmp.path.clone(),
        Arc::clone(&fleet),
        Arc::new(AllowLicense),
    ));
    let failover = Arc::new(
        FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::clone(&auth_dyn),
            Arc::clone(&fleet),
            Arc::clone(&sink_dyn),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
            FailoverConfig {
                max_accounts_per_request: 1,
                max_same_account_retries: 0,
                ..Default::default()
            },
        )
        .with_codex_client(codex_client),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_dyn,
        fleet_store: Arc::clone(&fleet),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: sink_dyn,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::default()),
        direct_dialer: Arc::new(ClusterDirectDialer::new()),
        observability: None,
    };
    let ws_state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        DataplaneMode::All,
        "127.0.0.1:1",
        Some(dp),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());

    let (gw_task, mut tcp) = open_raw_responses_ws(ws_state.clone(), &raw_key).await;

    // 1. Happy path: client sends `response.cancel` -> upstream returns `response.incomplete` with usage.
    rfc6455_write_masked_text(
        &mut tcp,
        r#"{"type":"response.create","model":"gpt-5.4","input":"hello ws cancel"}"#,
    )
    .await;

    // Wait until we observe response.created and at least one text delta.
    let mut active_id = String::new();
    let mut saw_delta = false;
    while !saw_delta {
        let frame: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
        if frame["type"] == "response.created" {
            active_id = frame["response"]["id"].as_str().unwrap().to_owned();
        }
        if frame["type"] == "response.output_text.delta" {
            saw_delta = true;
        }
    }
    assert_eq!(active_id, "resp_ws_cancel_ok");

    rfc6455_write_masked_text(
        &mut tcp,
        &json!({ "type": "response.cancel", "response_id": active_id }).to_string(),
    )
    .await;

    let mut saw_ack = false;
    let terminal: Value = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let v: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
            if v["type"] == "response.interrupt.accepted" {
                saw_ack = true;
                continue;
            }
            if v["type"] == "response.incomplete" {
                return v;
            }
        }
    })
    .await
    .expect("timed out waiting for response.incomplete after cancel");
    assert!(
        saw_ack,
        "expected response.interrupt.accepted before terminal"
    );
    assert_eq!(
        terminal["response"]["incomplete_details"]["reason"],
        "interrupted"
    );
    assert_eq!(
        terminal["response"]["usage"]["output_tokens"], 45,
        "downstream WS terminal frame must carry real upstream usage: {terminal}"
    );
    assert_eq!(terminal["response"]["usage"]["input_tokens"], 120);

    // Wait for background pump to record billing delta and release lease.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if engine.health().active_leases == 0 && !auth.deltas.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for billing delta after WS cancel");

    {
        let calls = interrupts.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "resp_ws_cancel_ok");
    }
    {
        let deltas = auth.deltas.lock().unwrap();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 100);
        assert_eq!(deltas[0].cache_read, 20);
        assert!(deltas[0].tokens_out > 0);
        assert_eq!(deltas[0].tokens_out, 45);
    }
    {
        let rows = sink.usage_rows.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Some(499));
        assert_eq!(rows[0].final_state.as_deref(), Some("cancelled"));
        assert_eq!(rows[0].output_tokens, 45);
    }

    // 2. Fallback path: upstream accepts interrupt but hangs -> after cancel_drain_timeout_ms,
    //    WS receives synthetic response.incomplete without fabricated usage, and no new billing delta.
    rfc6455_write_masked_text(
        &mut tcp,
        r#"{"type":"response.create","model":"gpt-5.4","input":"HANG_ON_INTERRUPT please"}"#,
    )
    .await;
    let mut hang_id = String::new();
    let mut saw_hang_delta = false;
    while !saw_hang_delta {
        let frame: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
        if frame["type"] == "response.created" {
            hang_id = frame["response"]["id"].as_str().unwrap().to_owned();
        }
        if frame["type"] == "response.output_text.delta" {
            saw_hang_delta = true;
        }
    }
    assert_eq!(hang_id, "resp_ws_hang");
    rfc6455_write_masked_text(
        &mut tcp,
        &json!({ "type": "response.cancel", "response_id": hang_id }).to_string(),
    )
    .await;
    let fallback_terminal: Value = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let v: Value = serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
            if v["type"] == "response.incomplete" {
                return v;
            }
        }
    })
    .await
    .expect("timed out waiting for fallback response.incomplete");
    assert_eq!(
        fallback_terminal["response"]["incomplete_details"]["reason"],
        "interrupted"
    );
    assert!(
        fallback_terminal["response"].get("usage").is_none(),
        "fallback frame must not fabricate usage when none was observed: {fallback_terminal}"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if engine.health().active_leases == 0 && sink.usage_rows.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for fallback turn teardown");
    assert_eq!(
        auth.deltas.lock().unwrap().len(),
        1,
        "timeout fallback with zero observed usage must not add a billing delta"
    );

    gw_task.abort();
    codex_task.abort();
}
