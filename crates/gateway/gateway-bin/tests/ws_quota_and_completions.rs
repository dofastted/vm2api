#![cfg(unix)]

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_bin::{
    DataplaneMode, DataplanePlatforms, GatewayConfig, GatewayHttpState, GatewayRole,
    HandoverCoordinator, WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{
    CacheInvalidator, DbBackend, PgPool, build_pg_pool, hmac_sha256_hex,
    resolve_api_key_hash_secret,
};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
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
            "kin-gw-ws-{prefix}-{}-{nanos}-{n}",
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

async fn rfc6455_write_masked_text(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x81); // FIN + text frame
    if payload.len() <= 125 {
        frame.push(0x80 | (payload.len() as u8));
    } else if payload.len() <= 65535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream.write_all(&frame).await.expect("write ws frame");
}

async fn rfc6455_read_server_text(stream: &mut TcpStream) -> String {
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.expect("read ws hdr");
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7f) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.expect("read ws len16");
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.expect("read ws len64");
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await.expect("read ws mask");
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            stream
                .read_exact(&mut payload)
                .await
                .expect("read ws payload");
        }
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        if opcode == 0x9 {
            // Reply pong
            let mut pong = vec![0x8A, 0x80 | (payload.len() as u8), 0, 0, 0, 0];
            pong.extend_from_slice(&payload);
            let _ = stream.write_all(&pong).await;
            continue;
        }
        assert_eq!(opcode, 0x1, "expected text ws frame, got opcode {opcode}");
        return String::from_utf8(payload).expect("valid utf8 ws frame");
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
            "ws_{clean}_{}_{}_{n}",
            std::process::id(),
            nanos % 1_000_000
        );
        let admin = build_pg_pool(&base_url, 2).expect("build admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create isolated ws test schema");
        drop(client);
        admin.close();

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let pool = build_pg_pool(&url, 2).expect("build ws test pg pool");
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

async fn seed_minimal_pg(pool: &PgPool, raw_api_key: &str, quota_usd: f64) {
    let secret = resolve_api_key_hash_secret(None);
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_api_key.as_bytes());
    let client = pool.get().await.expect("get pg client for ws seed");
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
            CREATE TABLE IF NOT EXISTS api_endpoint_models (
                id TEXT PRIMARY KEY,
                endpoint_id TEXT NOT NULL,
                sort INTEGER NOT NULL DEFAULT 0,
                upstream_name TEXT NOT NULL,
                alias TEXT NOT NULL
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
                image_billing_snapshot JSONB,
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
                signature TEXT,
                chunk_signatures TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_dynamic_rules (
                rule_id TEXT PRIMARY KEY,
                category TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'shadow',
                phrases_json TEXT NOT NULL,
                confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
                distinct_principals INTEGER NOT NULL DEFAULT 1,
                principal_hashes_json TEXT NOT NULL DEFAULT '[]',
                source_request_id TEXT,
                upstream_error_preview TEXT,
                sample_preview TEXT,
                hit_count BIGINT NOT NULL DEFAULT 0,
                shadow_hit_count BIGINT NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                promoted_at TEXT,
                expires_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_risk_dynamic_rules_status_expires
                ON risk_dynamic_rules (status, expires_at);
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
        .expect("seed pg ws schema");
    client
        .batch_execute(concat!(
            include_str!("../../../../migrations/034_credential_health_states.sql"),
            include_str!("../../../../migrations/047_codex_penalty_grant.sql"),
            include_str!("../../../../migrations/048_codex_health_grant.sql"),
            include_str!("../../../../migrations/050_scheduler_session_seats.sql"),
            include_str!("../../../../migrations/051_scheduler_sticky_callers.sql"),
            include_str!("../../../../migrations/052_scheduler_stand_in.sql"),
            include_str!("../../../../migrations/053_scheduler_seat_retirement.sql"),
            include_str!("../../../../migrations/054_scheduler_seat_generations.sql"),
            include_str!("../../../../migrations/055_codex_drain_order.sql"),
            include_str!("../../../../migrations/056_scheduler_admission.sql"),
        ))
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO api_keys (id, name, key, key_hash, status, category, group_type, quota, quota_used) VALUES ('ak_ws_1', 'ws-key', $1, $2, 'active', 'oauth', 'all', $3, 0.0)",
            &[&raw_api_key, &key_hash, &quota_usd],
        )
        .await
        .expect("seed api_keys");
}

#[tokio::test]
async fn websocket_enforces_per_turn_quota_revocation_routing_gates_and_delegates_legacy_completions()
 {
    let Some(pg) = TestPg::open("ws_quota_gate").await else {
        return;
    };
    let tmp = TempDir::new("ws-quota-gate");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let routing_path = config_dir.join("routing.json");
    fs::write(&routing_path, r#"{"websocket":{"enabled":true}}"#).unwrap();

    // 1. Mock UDS `kin-codex-kernel` returning large token usage so Turn 1 exhausts the $0.01 quota.
    let codex_sock = run_dir.join("codex-kernel.sock");
    let codex_hits = Arc::new(AtomicUsize::new(0));
    let codex_hits_srv = Arc::clone(&codex_hits);
    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();
    let codex_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/internal/v1/codex/responses",
            post(move |_body: Bytes| {
                let hits = Arc::clone(&codex_hits_srv);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let sse = format!(
                        concat!(
                            "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_t{n}\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}}}\n\n",
                            "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"Turn {n} OK\"}}\n\n",
                            "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_t{n}\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Turn {n} OK\"}}]}}],\"usage\":{{\"input_tokens\":50000,\"output_tokens\":10000}}}}}}\n\n",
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

    // 2. Mock hosted Node `:8788` serving authentic OpenAI Legacy `text_completion` for `/v1/completions`.
    let node_completions_hits = Arc::new(AtomicUsize::new(0));
    let nc_hits_srv = Arc::clone(&node_completions_hits);
    let mock_node = Router::new().route(
        "/v1/completions",
        post(move |_body: Bytes| {
            let hits = Arc::clone(&nc_hits_srv);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id": "cmpl-node-legacy-1",
                    "object": "text_completion",
                    "created": 1_700_000_000,
                    "model": "gpt-5.4",
                    "choices": [{
                        "index": 0,
                        "text": "Legacy completion from Node",
                        "logprobs": null,
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 4, "completion_tokens": 4, "total_tokens": 8 }
                }))
            }
        }),
    );
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = node_listener.local_addr().unwrap();
    let node_task = tokio::spawn(async move {
        let _ = axum::serve(node_listener, mock_node).await;
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());

    let raw_key = "sk-ws-per-turn-quota";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: routing_path.clone(),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::All,
        dataplane_platforms: DataplanePlatforms::all(),
        manage_node: false,
        ..Default::default()
    };
    // Seed key with tight $0.01 quota so Turn 1 ($0.10+) pushes it over quota!
    seed_minimal_pg(&pg.pool, raw_key, 0.01).await;
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired.store.risk.refresh_all().await.unwrap();

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-ws-quota"),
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
        daily_session_creations: vec![],
        ..Default::default()
    });

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let ws_state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::All,
        node_addr.to_string(),
        Some(wired.dataplane.clone()),
    )
    .with_dataplane_platforms(DataplanePlatforms::all());

    let app = build_gateway_router(ws_state.clone());

    // A) `POST /v1/completions` delegates to hosted Node and preserves `object: "text_completion"` (`choices[0].text`)!
    let legacy_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/completions")
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gpt-5.4","prompt":"Say hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy_resp.status(), StatusCode::OK);
    let legacy_bytes = legacy_resp.into_body().collect().await.unwrap().to_bytes();
    let legacy_json: Value = serde_json::from_slice(&legacy_bytes).unwrap();
    assert_eq!(legacy_json["object"], "text_completion");
    assert_eq!(
        legacy_json["choices"][0]["text"],
        "Legacy completion from Node"
    );
    assert_eq!(node_completions_hits.load(Ordering::SeqCst), 1);

    // B) Open real TCP WebSocket `GET /v1/responses` while key still has $0.01 remaining quota.
    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let gw_task = tokio::spawn(async move {
        let _ = axum::serve(gw_listener, app).await;
    });

    let mut tcp = TcpStream::connect(gw_addr).await.unwrap();
    let upgrade_req = format!(
        "GET /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {raw_key}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    tcp.write_all(upgrade_req.as_bytes()).await.unwrap();
    let mut hs_buf = vec![0u8; 512];
    let n = tcp.read(&mut hs_buf).await.unwrap();
    let hs_str = String::from_utf8_lossy(&hs_buf[..n]);
    assert!(
        hs_str.starts_with("HTTP/1.1 101"),
        "expected WS 101 upgrade, got: {hs_str}"
    );

    // Turn 1 succeeds and consumes > $0.01 USD (triggering sync quota-cap billing flush + cache invalidation).
    let turn_msg =
        r#"{"type":"response.create","response":{"model":"gpt-5.4","input":"Turn one"}}"#;
    rfc6455_write_masked_text(&mut tcp, turn_msg).await;
    loop {
        let frame_txt = rfc6455_read_server_text(&mut tcp).await;
        let v: Value = serde_json::from_str(&frame_txt).unwrap();
        if v["type"] == "response.completed" {
            break;
        }
    }
    assert_eq!(codex_hits.load(Ordering::SeqCst), 1);
    let _ = wired.store.auth.drain_billing().await.unwrap();
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("test"));

    // Turn 2 on the SAME already-open WebSocket MUST be rejected with `quota_exhausted` (zero upstream hits)!
    rfc6455_write_masked_text(&mut tcp, turn_msg).await;
    let t2_frame = rfc6455_read_server_text(&mut tcp).await;
    let t2_json: Value = serde_json::from_str(&t2_frame).unwrap();
    assert_eq!(t2_json["type"], "error");
    assert_eq!(t2_json["status"], 429);
    assert_eq!(t2_json["error"]["code"], "quota_exhausted");
    assert_eq!(
        codex_hits.load(Ordering::SeqCst),
        1,
        "exhausted key must not dispatch Turn 2 upstream over open WebSocket"
    );

    // C) Restore quota, then disable key mid-session -> Turn 3 rejected with `api_key_disabled`.
    pg.pool
        .get()
        .await
        .unwrap()
        .execute(
            "UPDATE api_keys SET quota = 100.0, status = 'disabled' WHERE id = 'ak_ws_1'",
            &[],
        )
        .await
        .unwrap();
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("test"));

    rfc6455_write_masked_text(&mut tcp, turn_msg).await;
    let t3_frame = rfc6455_read_server_text(&mut tcp).await;
    let t3_json: Value = serde_json::from_str(&t3_frame).unwrap();
    assert_eq!(t3_json["type"], "error");
    assert_eq!(t3_json["status"], 403);
    assert_eq!(t3_json["error"]["code"], "api_key_disabled");
    assert_eq!(codex_hits.load(Ordering::SeqCst), 1);

    // D) Re-enable key, set `codex.upstream_transport = "http"` -> `generate: false` warmup rejected with `unsupported_prewarm`.
    pg.pool
        .get()
        .await
        .unwrap()
        .execute(
            "UPDATE api_keys SET status = 'active' WHERE id = 'ak_ws_1'",
            &[],
        )
        .await
        .unwrap();
    wired
        .store
        .cache
        .invalidate_prefixes(&["apikey:".into()], Some("test"));
    fs::write(
        &routing_path,
        r#"{"websocket":{"enabled":true},"codex":{"upstream_transport":"http","websocket":{"enabled":true}}}"#,
    )
    .unwrap();
    wired.store.runtime_view.refresh_files_now();

    let warmup_msg = r#"{"type":"response.create","response":{"model":"gpt-5.4","generate":false,"input":"prewarm"}}"#;
    rfc6455_write_masked_text(&mut tcp, warmup_msg).await;
    let t4_frame = rfc6455_read_server_text(&mut tcp).await;
    let t4_json: Value = serde_json::from_str(&t4_frame).unwrap();
    assert_eq!(t4_json["type"], "error");
    assert_eq!(t4_json["status"], 400);
    assert_eq!(t4_json["error"]["code"], "unsupported_prewarm");

    // E) Disable WebSocket in live `routing.json` -> open connection rejects Turn 5 with `websocket_disabled`,
    //    AND new HTTP WebSocket handshake fails with HTTP 403 `websocket_disabled`!
    fs::write(&routing_path, r#"{"websocket":{"enabled":false}}"#).unwrap();
    wired.store.runtime_view.refresh_files_now();

    rfc6455_write_masked_text(&mut tcp, turn_msg).await;
    let t5_frame = rfc6455_read_server_text(&mut tcp).await;
    let t5_json: Value = serde_json::from_str(&t5_frame).unwrap();
    assert_eq!(t5_json["type"], "error");
    assert_eq!(t5_json["status"], 403);
    assert_eq!(t5_json["error"]["code"], "websocket_disabled");

    let mut tcp2 = TcpStream::connect(gw_addr).await.unwrap();
    tcp2.write_all(upgrade_req.as_bytes()).await.unwrap();
    let mut hs2_buf = vec![0u8; 1024];
    let n2 = tcp2.read(&mut hs2_buf).await.unwrap();
    let hs2_str = String::from_utf8_lossy(&hs2_buf[..n2]);
    assert!(
        hs2_str.starts_with("HTTP/1.1 403") && hs2_str.contains("websocket_disabled"),
        "expected HTTP 403 websocket_disabled on new handshake, got: {hs2_str}"
    );

    drop(tcp);
    drop(tcp2);
    wired.stop_background_jobs();
    gw_task.abort();
    codex_task.abort();
    node_task.abort();
    pg.cleanup().await;
}
