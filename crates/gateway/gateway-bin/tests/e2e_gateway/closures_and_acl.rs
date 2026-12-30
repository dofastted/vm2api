use super::fixtures::TempDir;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use axum::Json;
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
    CacheInvalidator, DbBackend, FleetSnapshotStore, LogSink, hmac_sha256_hex,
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
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tower::ServiceExt;

pub(crate) async fn mode_all_parity_master_panel_auth_rate_limit_count_tokens_refusal_and_raw_sse_e2e()
 {
    use gateway_bin::GatewayRateLimiter;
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
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);

    let raw_managed_key = "sk-managed-parity-key";
    let raw_master_key = "sk-master-parity-key";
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
    let state = GatewayHttpState::new(Arc::clone(&handover), Some(dp))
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

#[tokio::test]
async fn pool_patch_judges_subnet_risk_on_replacement_members() {
    use super::fixtures::http::resp_json_and_status;
    use vm2_panel::{
        config::{Env, PanelConfig},
        p7, p10,
        state::PanelStateBuilder,
        store::{MemorySessions, MemorySettings, MemoryUsers},
    };
    use vm2_store::migrations::{LockScope, MigrateOptions, MigrationSource, apply_migrations};

    let Some(pg) = TestPg::open("pool_patch").await else {
        return;
    };
    apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(pg.url.clone()),
            ..Default::default()
        },
        &MigrateOptions {
            source: MigrationSource::Embedded,
            lock_scope: LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pg.pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    pg.pool.get().await.unwrap().batch_execute(
        "INSERT INTO scheduler_pools (id,slug,name,description,enabled,provider_scope,created_at,updated_at)
         VALUES ('p','pool','Pool','',1,'anthropic','now','now');
         INSERT INTO scheduler_pool_members (pool_id,node_type,node_id,created_at,updated_at)
         VALUES ('p','claude_vm','old','now','now');
         INSERT INTO proxies (id,host,bound_vm_id) VALUES
         ('a','192.0.2.1','vm-a'), ('b','192.0.2.2','vm-b')",
    ).await.unwrap();
    let tmp = TempDir::new("pool-patch");
    let state = PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([("KIN_API_KEY", "sk-pool-patch")])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .p10(Arc::new(p10::P10Deps::new(&tmp.path)))
    .p7(Arc::new(p7::P7Deps {
        store: store.clone(),
        slots: Arc::new(p7::NoSlotViews),
        gemini: Arc::new(p7::NoGemini),
        scheduler: Arc::new(p7::NoSchedulerHooks),
        routing: Arc::new(p7::DefaultRouting),
        proxies: None,
        cluster: None,
        cluster_cache: Default::default(),
        machines: None,
    }))
    .build();
    let app = vm2_panel::app::panel_app(state);
    let a = json!({"node_type":"claude_vm","node_id":"vm-a"});
    let b = json!({"node_type":"claude_vm","node_id":"vm-b"});
    // `/24` sharing only warns unless `KIN_PROXY_RISK_ENFORCE` is set, and it is judged on the
    // replacement members: the second patch no longer shares a subnet, so it carries no warning.
    for (members, saved, warned) in [
        (json!([a, b]), vec!["vm-a", "vm-b"], true),
        (json!([a]), vec!["vm-a"], false),
    ] {
        let req = Request::patch("/api/panel/pools/p")
            .header("authorization", "Bearer sk-pool-patch")
            .header("content-type", "application/json")
            .body(Body::from(json!({"members":members}).to_string()))
            .unwrap();
        let (status, _, body) = resp_json_and_status(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let conflict = body["data"]["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|w| w["code"] == "proxy_subnet_conflict"));
        assert_eq!(conflict, warned, "{body}");
        let pool = store.scheduler_pools().get("p").await.unwrap().unwrap();
        let mut ids: Vec<_> = pool.members.iter().map(|m| m.node_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, saved);
    }
    pg.cleanup().await;
}

pub(crate) async fn migrated_cluster_node_without_a_live_link_is_offline() {
    use vm2_cluster::repo::NodeRepo;
    use vm2_store::migrations::{LockScope, MigrateOptions, MigrationSource, apply_migrations};

    let Some(pg) = TestPg::open("cluster_offline").await else {
        return;
    };
    let tmp = TempDir::new("cluster-offline");
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.join("data"),
        routing_file: tmp.path.join("routing.json"),
        database_url: Some(pg.url.clone()),
        ..Default::default()
    };
    apply_migrations(
        &cfg.to_store_config(),
        &MigrateOptions {
            source: MigrationSource::Embedded,
            lock_scope: LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let client = pg.pool.get().await.unwrap();
    client.batch_execute(
        "INSERT INTO cluster_nodes (id, label, host, username, auth_type, host_key_alg,
                                    host_key_sha256, created_at, updated_at)
         VALUES ('remote', 'Remote', '127.0.0.1', 'test', 'key', 'ssh-ed25519', 'test', 'now', 'now')",
    ).await.unwrap();
    drop(client);
    fs::create_dir_all(&cfg.data_dir).unwrap();
    fs::create_dir_all(tmp.path.join("vms")).unwrap();
    fs::write(&cfg.routing_file, "{}").unwrap();
    fs::write(
        tmp.path.join("vms/vm-1.json"),
        json!({
            "id": "vm-1", "status": "running", "node_id": "remote",
            "proxy_cli_enabled": true, "proxy": { "scheme": "local" }
        })
        .to_string(),
    )
    .unwrap();
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired = WiredGatewayRuntime::open(&cfg, engine.clone())
        .await
        .unwrap();
    let store = vm2_store::Store::from_gateway(&wired.store);
    let repo = vm2_cluster::store_repo::StoreRepo::new(store);
    let nodes = repo.list().await.unwrap();
    assert_eq!(nodes[0].id(), "remote");
    let live = engine.live_snapshot();
    let slot = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm-1")
        .unwrap();
    assert!(!slot.schedulable);
    assert_eq!(slot.unschedulable_reason.as_deref(), Some("node_offline"));
    wired.stop_background_jobs();
    drop(wired);
    pg.cleanup().await;
}

/// A node slot behind an IPv6 proxy starts exactly when the pool's IPv6 switch is on, without a
/// restart of the control plane in between; the running slot then reloads.
#[cfg(unix)]
pub(crate) async fn node_slot_start_follows_the_ipv6_switch() {
    use super::fixtures::node::NodeRig;
    use vm2_cluster::node_boot::StartArgs;

    let codex = json!({ "platform": "openai", "runtime": { "type": "docker" } });
    let Some(rig) = NodeRig::open("node_ipv6_start", "vm-1", codex).await else {
        return;
    };
    let node = rig.plane.runtime.node.get().unwrap().clone();
    for (on, code) in [(false, Some("ipv6_disabled")), (true, None)] {
        rig.set_ipv6(on).await;
        let boot = node.start(&rig.record("vm-1"), &StartArgs::default()).await;
        assert_eq!(boot.code.as_deref(), code, "ipv6 {on}: {boot:?}");
        assert_eq!(boot.ok, on, "ipv6 {on}: {boot:?}");
    }
    let reload = node.reload_node(&rig.record("vm-1")).await;
    assert!(reload.ok, "{reload:?}");
    assert_eq!(reload.action, "reloaded", "{reload:?}");
    rig.close().await;
}

/// A start that finds the pool busy waits for it instead of taking the switch for off, which
/// would leave the account marked as failed to start.
#[cfg(unix)]
pub(crate) async fn node_slot_start_waits_for_a_busy_proxy_pool() {
    use super::fixtures::node::NodeRig;
    use vm2_slot::json_bridge::obj_to_serde;
    use vm2_slot::lifecycle::power::RecoverOpts;

    let codex = json!({ "platform": "openai", "runtime": { "type": "docker" } });
    let Some(rig) = NodeRig::open("node_ipv6_busy", "vm-1", codex).await else {
        return;
    };
    rig.set_ipv6(true).await;
    *rig.node_a.during_prepare.lock() = Some(rig.hold_pool(Duration::from_secs(6)));
    let opts = RecoverOpts {
        internal: true,
        ..Default::default()
    };
    let recovered = rig
        .plane
        .lifecycle
        .recover_with("vm-1", opts)
        .await
        .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    let report = Value::Object(obj_to_serde(&recovered.report));
    let record = Value::Object(obj_to_serde(&rig.record("vm-1")));
    let steps = &report["steps"];
    let start = steps
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "start")
        .unwrap_or_else(|| panic!("no start step: {steps}"));
    assert_eq!(
        start["ok"], true,
        "{steps}, unschedulable: {}",
        record["unschedulable"]
    );
    assert!(start["ms"].as_f64().unwrap() > 5_000.0, "{steps}");
    assert_ne!(record["unschedulable"]["reason"], "runtime_start_failed");
    assert_eq!(record["status"], "running");
    rig.close().await;
}

/// The migration check reads the same switch; a pool that stays busy counts as off, in bounded
/// time.
#[cfg(unix)]
pub(crate) async fn node_slot_migration_follows_the_ipv6_switch() {
    use super::fixtures::node::NodeRig;

    let kvm = json!({
        "platform": "anthropic", "dataplane": "wrap", "runtime": { "type": "kvm" },
    });
    let Some(rig) = NodeRig::open("node_ipv6_move", "vm-2", kvm).await else {
        return;
    };
    let registry = vm2_cluster::migration::Migrations::new();
    let migrations = gateway_bin::cp_wire::p6::migrations(
        &rig.plane,
        rig.engine.clone(),
        rig.routing.clone(),
        vm2_slot::env::SlotEnv::empty(),
        registry.clone(),
    );
    let refused = "请先绑定跨节点可用的 SOCKS 出口";
    // The check after the exit: the fake node has no container to move.
    let accepted = "原节点槽容器不存在";
    for (on, busy, error) in [
        (false, false, refused),
        (true, true, refused),
        (true, false, accepted),
    ] {
        rig.set_ipv6(on).await;
        if busy {
            rig.hold_pool(Duration::from_secs(12)).await;
        }
        migrations
            .start("vm-2", &json!({ "target_node_id": "node-b" }), false)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(9), async {
            while registry.busy(&rig.plane.vm_store, "vm-2") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("ipv6 {on}, busy {busy}: the check did not end"));
        let job = migrations.job("vm-2").await.unwrap().unwrap();
        assert_eq!(job["status"], "failed", "ipv6 {on}, busy {busy}: {job}");
        assert_eq!(job["error"], error, "ipv6 {on}, busy {busy}: {job}");
    }
    rig.close().await;
}

/// Closure 1.2 E2E: `cluster_node_direct_links` DB load + hot cache-invalidation refresh into
/// the shared `ClusterDirectDialer` wired across `CragUdsClient`, `CodexUdsClient`,
/// `CragGeminiClient`, and `AgentSessionClient`.
#[cfg(unix)]
pub(crate) async fn closure_1_2_direct_link_db_hydration_and_cache_invalidation_e2e() {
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
/// real HTTP `/v1/messages` + `/v1/responses` + `gemini-4-carbon` 1x OAuth billing and DB persistence.
#[cfg(unix)]
pub(crate) async fn closure_1_3_three_layer_pricing_override_and_multiplatform_e2e() {
    use gateway_bin::refresh_price_catalog_from_db;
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
        external_topology: true,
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

    // Verify 3-layer catalog also prices OpenAI `gpt-5.4` & Gemini `gemini-4-carbon` 1x OAuth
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
        (gem_oauth.total_cost - gem_apikey.total_cost).abs() < 1e-4,
        "gemini-4-carbon OAuth must be 1x apikey ({} vs {})",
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
    let state = GatewayHttpState::new(handover, Some(wired.dataplane.clone()));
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
    assert_eq!(resp.headers()["x-request-id"], "req_price_override_1");
    let ingress = resp.headers()["x-kin-ingress-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(ingress, "req_price_override_1");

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
                 FROM usage_logs WHERE request_id = $1",
                &[&ingress],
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
pub(crate) async fn closure_1_4_sticky_persistence_handover_and_cold_restart_hydration_e2e() {
    use gateway_store::{CredentialLifecycleDelta, SidebandObservabilitySink as _};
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
        ..Default::default()
    };

    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute(super::fixtures::pg::SCHEDULER_HEALTH_SCHEMA)
        .await
        .unwrap();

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
            raw_session_id: None,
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

    // The usage flush waits for a lock and must not use up the time of the scheduler state.
    let locker = pg.pool.get().await.unwrap();
    for (name, sql) in vm2_store::migrations::EMBEDDED_MIGRATIONS {
        if name.contains("credential_lifecycle") {
            locker.batch_execute(sql).await.unwrap();
        }
    }
    locker
        .batch_execute("BEGIN; LOCK TABLE credential_lifecycles IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    wired1
        .store
        .observability
        .record_lifecycle_delta(CredentialLifecycleDelta {
            slot_id: "ep1".into(),
            provider: "anthropic".into(),
            is_success: true,
            http_status: 200,
            ..Default::default()
        });

    let handover = HandoverCoordinator::new(GatewayRole::Leader, None);
    let mut last = Box::pin(handover.finalize_sigterm_with_persistence(
        Some(&wired1.dataplane.log_sink),
        Some(&wired1.store.auth),
        Some(&engine1),
        Some(&wired1.store.scheduler_store),
        Some(&wired1.store.observability),
    ));
    let stopped = tokio::time::timeout(Duration::from_secs(3), &mut last).await;
    assert!(
        stopped.is_err(),
        "the usage flush did not wait for the lock"
    );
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
    locker.batch_execute("ROLLBACK").await.unwrap();
    last.await;
    drop(locker);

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
/// and firing `/internal/v1/cancel` on client disconnect.
#[cfg(unix)]
pub(crate) async fn closure_1_5_agent_sessions_streaming_billing_cancel_and_fallback_e2e() {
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
                post(|wire: Bytes| async move {
                    let body: Value = serde_json::from_slice(&wire).unwrap();
                    let kernel_sid = body["session_id"]
                        .as_str()
                        .unwrap_or("ks_unknown")
                        .to_owned();
                    if let Some(text) = body["prompt"]
                        .as_str()
                        .and_then(|v| v.strip_prefix("fail:"))
                    {
                        let error = json!({
                            "type":"result", "subtype":"error_during_execution",
                            "result":text, "session_id":kernel_sid
                        });
                        return axum::response::Response::builder()
                            .header(header::CONTENT_TYPE, "application/x-ndjson")
                            .body(Body::from(format!("{error}\n")))
                            .unwrap();
                    }
                    if let Some(text) = body["prompt"]
                        .as_str()
                        .and_then(|s| s.strip_prefix("echo:"))
                    {
                        let masked = text.contains("REDACT");
                        if !masked {
                            let expected = json!({
                                "model":"claude-sonnet-4-6", "session_id":kernel_sid,
                                "prompt":"echo:native-private", "stream":body["stream"],
                                "request_id":body["request_id"]
                            });
                            assert_eq!(wire, serde_json::to_vec(&expected).unwrap());
                        }
                        let result = json!({
                            "type":"result", "subtype":"success", "session_id":kernel_sid,
                            "model":"claude-sonnet-4-6", "result":text, "masked":masked,
                            "usage":{"input_tokens":1,"output_tokens":1}
                        });
                        if body["stream"] == false {
                            return axum::response::Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, "application/json")
                                .body(Body::from(result.to_string()))
                                .unwrap();
                        }
                        let (first, second) = text.split_at(5);
                        let mut frames = String::new();
                        for part in [first, second, "["] {
                            let frame = json!({"type":"stream_event","event":{
                                "type":"content_block_delta", "index":0,
                                "delta":{"type":"text_delta","text":part}
                            }});
                            frames.push_str(&format!("{frame}\n"));
                        }
                        frames.push_str(&format!("{result}\n"));
                        return axum::response::Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/x-ndjson")
                            .body(Body::from(frames))
                            .unwrap();
                    }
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

    let raw_key = "sk-e2e-agent-1-5";
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        // The test hand-feeds the topology via `engine.bootstrap` below (legacy Node owner path).
        external_topology: true,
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
    let state = GatewayHttpState::new(Arc::clone(&handover), Some(dp.clone()));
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
    assert_eq!(resp.headers()["x-request-id"], "req_agent_e2e_1");
    let ingress = resp.headers()["x-kin-ingress-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(ingress, "req_agent_e2e_1");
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
        .flush_pending(Duration::from_secs(3))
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
                 FROM usage_logs WHERE request_id = $1",
                &[&ingress],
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
        .clone()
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

    // The same UDS kernel echoes whatever the authenticated proxy sent. The
    // indicator comes from the kernel, before the gateway restores the reply.
    for vendor in ["google", "openai", "anthropic", "unconfigured"] {
        let mut policy = json!({"logging":{"mode":"debug"}});
        vm2_core::routing::vendors::migrate(&mut policy).unwrap();
        if vendor == "unconfigured" {
            policy["vendors"]["anthropic"]["redaction"] =
                json!({"enabled":true,"unconfigured":true});
        } else {
            policy["vendors"][vendor]["redaction"] =
                json!({"enabled":true,"words":["native-private"]});
        }
        fs::write(&cfg.routing_file, policy.to_string()).unwrap();
        wired.store.runtime_view.reload_routing_now();
        for (stream, failure) in [(false, false), (true, false), (true, true)] {
            if failure && vendor != "anthropic" {
                continue;
            }
            let prompt = if failure {
                "fail:native-private"
            } else {
                "echo:native-private"
            };
            let req = json!({
                "model":"claude-sonnet-4-6", "session_id":"pub-echo",
                "prompt":prompt, "stream":stream
            });
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/agent/sessions")
                        .header("x-api-key", raw_key)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let ingress = response.headers()["x-kin-ingress-id"]
                .to_str()
                .unwrap()
                .to_owned();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let text = std::str::from_utf8(&bytes).unwrap();
            if vendor == "unconfigured" {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert!(text.contains("redaction_failed_closed"));
                assert!(!text.contains("native-private"));
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{text}");
            if vendor == "anthropic" {
                wired
                    .store
                    .logs
                    .flush_pending(Duration::from_secs(3))
                    .await
                    .unwrap();
                let client = pg.pool.get().await.unwrap();
                let row = client
                    .query_one(
                        "SELECT d.record_json, row_to_json(u)::text FROM request_log_debug d
                         JOIN usage_logs u USING(request_id) WHERE d.request_id=$1",
                        &[&ingress],
                    )
                    .await
                    .unwrap();
                let debug: String = row.get(0);
                let usage: String = row.get(1);
                assert!(debug.contains("REDACT"));
                assert!(!debug.contains("native-private"));
                assert!(!usage.contains("native-private"));
            }
            if failure {
                assert!(text.contains("error_during_execution") && text.contains("REDACT"));
                assert!(!text.contains("native-private"));
                continue;
            }
            assert!(!text.contains("REDACT"));
            let frames: Vec<Value> = text
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            let last = frames.last().unwrap();
            assert_eq!(last["masked"], vendor == "anthropic", "{text}");
            assert_eq!(last["result"], "native-private");
            if stream {
                let joined: String = frames
                    .iter()
                    .filter_map(|v| v.pointer("/event/delta/text").and_then(Value::as_str))
                    .collect();
                assert_eq!(joined, "native-private[");
            }
        }
    }
    fs::write(&cfg.routing_file, "{}").unwrap();
    wired.store.runtime_view.reload_routing_now();

    wired.stop_background_jobs();
    uds_task.abort();
    drop(wired);
    pg.cleanup().await;
}

/// Closure 1.6 E2E: Real Rust HTTP inference populates `credential_lifecycles`, writes gzipped
/// SHA-256 verified `evidence_files` on refusal & session snapshot, and accumulates DB-side
/// atomic `api_keys` sliding window usage without clobbering.
#[cfg(unix)]
pub(crate) async fn closure_1_6_sideband_observability_evidence_and_atomic_windows_e2e() {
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
        r#"{"claude_code_only":false,"evidence":{"snapshot_enabled":true}}"#,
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
        external_topology: true,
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
    let state = GatewayHttpState::new(handover, Some(wired.dataplane.clone()));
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
pub(crate) async fn legacy_scope_admin_key_managed_proxy_vm_opus_and_503_observability() {
    use gateway_bin::sync_runtime_vm_telemetry;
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
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);

    let raw_admin_key = "sk-kin-test-admin-key";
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
    let state = GatewayHttpState::new(handover, Some(wired.dataplane.clone()));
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
    assert_eq!(err_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(err_resp.headers()["x-request-id"], "req_mp_503_obs");
    let ingress = err_resp.headers()["x-kin-ingress-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(ingress, "req_mp_503_obs");
    assert!(err_resp.headers().contains_key(header::RETRY_AFTER));
    let err_body_bytes = err_resp.into_body().collect().await.unwrap().to_bytes();
    let err_json: Value = serde_json::from_slice(&err_body_bytes).unwrap();
    assert_eq!(err_json["error"]["code"], "pool_overloaded");
    assert_eq!(err_json["error"]["message"], "号池负载过高，稍后再试");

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
                 FROM usage_logs WHERE request_id = $1",
                &[&ingress],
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
pub(crate) async fn multi_tier_key_acl_parity_blocks_pool_hijack_cross_family_resource_escalation_and_unauthorized_agent_sessions()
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
        external_topology: true,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
    let state = GatewayHttpState::new(Arc::clone(&handover), Some(wired.dataplane.clone()));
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
    assert_eq!(resp_gem_res_msg.status(), StatusCode::TOO_MANY_REQUESTS);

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

pub(crate) async fn e2e_daily_session_hydration_flush_and_sub_key_cooldown_persistence() {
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
        external_topology: true,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
            raw_session_id: None,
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
    let state = GatewayHttpState::new(handover, Some(wired2.dataplane.clone()));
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
