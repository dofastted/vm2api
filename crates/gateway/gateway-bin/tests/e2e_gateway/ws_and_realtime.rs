use super::fixtures::TempDir;
use super::fixtures::http::resp_json_and_status;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use super::fixtures::ws::{
    assert_responses_ws_close_reply, open_raw_responses_ws, open_warmed_responses_ws,
    rfc6455_read_server_text, rfc6455_write_masked_text,
};
#[cfg(unix)]
use super::fixtures::ws::{
    open_raw_responses_ws_with_headers, rfc6455_read_server_close_code, rfc6455_write_masked_binary,
};
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::routing::post;
use bytes::Bytes;
use compact_str::CompactString;
use gateway_bin::{
    DATAPLANE_NODE_TYPES, GatewayConfig, GatewayHttpState, GatewayRole, HandoverCoordinator,
    WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{AuthStore, CacheInvalidator, DbBackend, FleetSnapshotStore, LogSink};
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
use std::time::Duration;
use tokio::net::TcpListener;
use tower::ServiceExt;

// #4069: the regular Rust CI job has no PostgreSQL service. Exercise the actual
// Responses session and its queued Close reply even when the full E2E below skips.
pub(crate) async fn responses_ws_echoes_close_after_warmup_without_postgres() {
    use gateway_store::{AuthStoreConfig, GatewayAuthStore};

    let tmp = TempDir::new("ws-close");
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.join("data"),
        routing_file: tmp.path.join("routing.json"),
        // The runtime needs a pool config, but local auth and warmup need no database.
        database_url: Some("postgresql://test@127.0.0.1:1/test?sslmode=disable".to_owned()),
        pg_connect_timeout_ms: 500,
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
pub(crate) async fn wave3_websocket_responses_warmup_continuation_platform_fallback_and_live_jev_e2e()
 {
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

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);

    let raw_key = "sk-wave3-ws-key";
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
    let ws_state = GatewayHttpState::new(Arc::clone(&handover), Some(wired.dataplane.clone()));
    let (gw_task, mut tcp, warmup_resp_id) = tokio::time::timeout(
        Duration::from_secs(5),
        open_warmed_responses_ws(ws_state.clone(), raw_key),
    )
    .await
    .expect("timed out waiting for Responses warmup");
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

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_delta = false;
    let mut saw_completed = false;
    while !saw_completed {
        let frame_txt = tokio::time::timeout_at(deadline, rfc6455_read_server_text(&mut tcp))
            .await
            .expect("timed out waiting for WS continuation");
        assert!(!frame_txt.contains("[DONE]"));
        let v: Value = serde_json::from_str(&frame_txt).unwrap();
        assert!(
            !matches!(v["type"].as_str(), Some("error" | "response.failed")),
            "WS continuation failed: {v}"
        );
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

    wired.stop_background_jobs();
    gw_task.abort();
    codex_task.abort();
    jev_task.abort();
    drop(wired);
    pg.cleanup().await;
}

pub(crate) async fn codex_files_and_realtime_abi2_security_isolation_stickiness_and_ws_relay_e2e() {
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
    #[derive(Default)]
    struct RowSink(std::sync::Mutex<Vec<(String, i32, Option<f64>)>>);
    #[async_trait]
    impl LogSink for RowSink {
        fn enqueue_usage(&self, row: UsageLogRow) {
            if let (Some(model), Some(status)) = (row.model, row.status) {
                self.0.lock().unwrap().push((model, status, row.total_cost));
            }
        }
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
        vms: std::sync::Mutex<Vec<Arc<VmRuntimeRecord>>>,
        routing: std::sync::Mutex<Arc<RoutingSnapshot>>,
    }
    impl FleetSnapshotStore for TwoVmFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::clone(&self.routing.lock().unwrap())
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            let vms = self.vms.lock().unwrap();
            vms.iter().find(|v| v.vm_id.as_str() == vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.lock().unwrap().clone()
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

    // (op, account, forwarded body)
    let video_ops: Arc<std::sync::Mutex<Vec<(String, String, Value)>>> = Arc::default();

    // `session-id`, `x-session-id` and `voice-session-id` of every realtime create and sideband
    let realtime_sessions: Arc<std::sync::Mutex<Vec<[Option<String>; 3]>>> = Arc::default();

    let uds_listener = UnixListener::bind(&shared_sock).unwrap();
    let srv_vo = Arc::clone(&video_ops);
    let srv_rt = Arc::clone(&realtime_sessions);
    // Added to every account's `binding_generation`: a changed value is another login.
    let rebound = Arc::new(AtomicUsize::new(0));
    let srv_rebound = Arc::clone(&rebound);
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
            let vo = Arc::clone(&srv_vo);
            let rt = Arc::clone(&srv_rt);
            let rebound = Arc::clone(&srv_rebound);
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
                    let vo = Arc::clone(&vo);
                    let rt = Arc::clone(&rt);
                    let rebound = rebound.load(Ordering::SeqCst);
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
                        if path.ends_with("/realtime/calls") || path.ends_with("/sideband") {
                            let sent =
                                ["session-id", "x-session-id", "voice-session-id"].map(|name| {
                                    let value = req.headers().get(name)?;
                                    Some(value.to_str().unwrap().to_owned())
                                });
                            rt.lock().unwrap().push(sent);
                        }
                        if req.method() == http::Method::GET && path == "/internal/v1/describe" {
                            let cap_list = if caps.load(Ordering::SeqCst) {
                                json!([
                                    "responses",
                                    "files_upload",
                                    "realtime_calls",
                                    "video_files_v1",
                                    "video_mcp_v1"
                                ])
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
                                    {"ref": "vm-codex-a", "env_generation": 2, "binding_generation": 101 + rebound},
                                    {"ref": "vm-codex-b", "env_generation": 3, "binding_generation": 202 + rebound}
                                ]
                            })
                            .to_string();
                            return Ok(http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from(body)))
                                .unwrap());
                        }
                        if let Some((account, op)) = path
                            .strip_prefix("/internal/v1/accounts/")
                            .and_then(|rest| rest.split_once("/ops/images_"))
                        {
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let envelope = serde_json::from_slice::<Value>(&raw).unwrap();
                            let current = rebound + if account == "vm-codex-a" { 101 } else { 202 };
                            let (status, reply) = match envelope["binding_generation"].as_u64() {
                                Some(binding) if binding != current as u64 => (
                                    StatusCode::CONFLICT,
                                    json!({"error": {"code": "account_binding_changed"}}),
                                ),
                                binding => {
                                    vo.lock().unwrap().push((
                                        format!("images_{op}"),
                                        account.to_owned(),
                                        json!({"bound": binding.is_some(), "images": envelope["body"]["images"]}),
                                    ));
                                    (
                                        StatusCode::OK,
                                        json!({"data": [{"b64_json": "iVBORw0KGgo="}]}),
                                    )
                                }
                            };
                            return Ok(http::Response::builder()
                                .status(status)
                                .header("x-kin-upstream-sent", "0")
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from(reply.to_string())))
                                .unwrap());
                        }
                        if let Some((account, op)) = path
                            .strip_prefix("/internal/v1/accounts/")
                            .and_then(|rest| rest.split_once("/ops/video_"))
                        {
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let mut envelope = serde_json::from_slice::<Value>(&raw).unwrap();
                            let body = envelope["body"].take();
                            let current = rebound + if account == "vm-codex-a" { 101 } else { 202 };
                            if envelope["binding_generation"] != current {
                                return Ok(http::Response::builder()
                                    .status(StatusCode::CONFLICT)
                                    .header("x-kin-upstream-sent", "0")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        br#"{"error":{"code":"account_binding_changed"}}"#,
                                    )))
                                    .unwrap());
                            }
                            let denied = body["file_name"]
                                .as_str()
                                .and_then(|name| name.strip_prefix("denied-"))
                                .and_then(|status| status.parse().ok());
                            let (status, reply) = match op {
                                "create" if denied.is_some() => (
                                    denied.unwrap(),
                                    json!({"error": {"code": "video_request_failed"}}),
                                ),
                                "mcp" if body["id"] == "huge" => {
                                    (200, json!({"result": "x".repeat(65 * 1024 * 1024)}))
                                }
                                "create" => (
                                    200,
                                    json!({"file_id": "file_video_1", "upload_url": "https://blob.invalid/put"}),
                                ),
                                "confirm" => (
                                    200,
                                    json!({"status": "success", "download_url": "https://blob.invalid/get"}),
                                ),
                                _ => (
                                    200,
                                    json!({"jsonrpc": "2.0", "id": body["id"], "result": {"content": []}}),
                                ),
                            };
                            vo.lock()
                                .unwrap()
                                .push((op.to_owned(), account.to_owned(), body));
                            return Ok(http::Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from(reply.to_string())))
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
                            // The first call below carries turn metadata with a workspace.
                            if n == 1 {
                                assert_eq!(
                                    req.headers()["x-codex-turn-metadata"],
                                    r#"{"sandbox":"none"}"#
                                );
                            }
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
    let slots = Arc::new(TwoVmFleet {
        vms: std::sync::Mutex::new(vec![vm_a, vm_b]),
        routing: std::sync::Mutex::new(Arc::new(RoutingSnapshot {
            raw: json!({"codex": {"workspace_privacy": {"enabled": true}}}),
            ..Default::default()
        })),
    });
    let set_media = |media: Value| {
        // Only the media switches change; the rest of the snapshot stays as it was.
        let mut current = slots.routing.lock().unwrap();
        let mut next = RoutingSnapshot::clone(&current);
        next.raw["codex"]["media"] = media;
        *current = Arc::new(next);
    };
    let fleet: Arc<dyn FleetSnapshotStore> = slots.clone();

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
    // Change weekly priority without changing member order or file ownership.
    let a_first = ("codex_vm:vm-codex-a", "codex_vm:vm-codex-b");
    let b_first = (a_first.1, a_first.0);
    let apply_cfg = |ver: u64, (first, second): (&str, &str)| {
        let make_node = |id: &'static str, nk: &'static str| BackendNodeConfig {
            node_key: CompactString::const_new(nk),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new(id),
            provider: Provider::Openai,
            protocol: None,
            owner_id: None,
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Auto7dReset,
            weight_tier: 1,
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
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-cxfr-e2e"),
            role: Role::Leader,
            config_version: Some(ver),
            initial_telemetry: super::fixtures::codex_weekly_order(engine.now_ms(), first, second),
            config_snapshot: ConfigSnapshot {
                config_version: ver,
                nodes: vec![
                    make_node("vm-codex-a", "codex_vm:vm-codex-a"),
                    make_node("vm-codex-b", "codex_vm:vm-codex-b"),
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
                            weight_tier_override: None,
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
    };
    apply_cfg(1, a_first);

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
    let rows = Arc::new(RowSink::default());
    let log_sink: Arc<dyn LogSink> = rows.clone();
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
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp),
    ));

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

    // B is now preferred for requests without an owner.
    apply_cfg(2, b_first);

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

    // C2) Direct video upload: every step stays on the creating key and account, unconfirmed or
    //     mismatched files never reach the kernel, and a video-only 403 leaves text turns alone.
    let video = |key: &'static str, path: &'static str, body: Value| {
        let app = app.clone();
        async move {
            let (status, _, body) = resp_json_and_status(
                app.oneshot(
                    Request::post(format!("/v1/openai/backend-api/{path}"))
                        .header("x-api-key", key)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await;
            (status.as_u16(), body)
        }
    };
    let create = |name: &str| json!({"file_name": name, "file_size": 9, "use_case": "codex", "codex_thread_id": "t1"});
    let metadata = |url: &str| {
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
            "name": "video_understanding.get_metadata",
            "arguments": {"path": {"file_id": "file_video_1", "download_url": url}}}})
    };
    let view = json!({"jsonrpc": "2.0", "id": "v", "method": "tools/call", "params": {
        "name": "video_understanding.video_view",
        "arguments": {"source_ref": "sediment://file_video_1"}}});
    let (a, b) = ("sk-tenant-a", "sk-tenant-b");
    let uploaded = "files/file_video_1/uploaded";

    let (st, denied) = video(a, "files", create("denied-403")).await;
    assert_eq!(st, 403, "{denied}");
    assert_eq!(
        video_ops.lock().unwrap().len(),
        2,
        "both accounts are tried"
    );
    video_ops.lock().unwrap().clear();

    // A cooled account would still answer, but only after queueing until the cooldown ends.
    let (st, created) = tokio::time::timeout(
        Duration::from_secs(5),
        video(a, "files", create("clip.mp4")),
    )
    .await
    .expect("a video-only 403 must not cool the account");
    assert_eq!(st, 200, "{created}");
    assert_eq!(created["upload_url"], "https://blob.invalid/put");
    let owner = video_ops.lock().unwrap()[0].1.clone();
    assert_eq!(owner, "vm-codex-b");
    // Prefer the other account from here on; the file must keep its own.
    apply_cfg(3, a_first);

    for (key, path, body) in [
        (b, uploaded, json!({})),
        (a, "files/file_unknown/uploaded", json!({})),
        (a, "ps/mcp", view.clone()),
    ] {
        let (st, body) = video(key, path, body).await;
        assert_eq!(st, 404, "{body}");
        assert_eq!(body["error"]["code"], "video_file_unavailable");
    }
    // With video off nothing new starts, but the upload above can still be confirmed.
    set_media(json!({"video": false}));
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    for (path, body) in [
        ("files", create("clip.mp4")),
        ("ps/mcp", list),
        ("ps/mcp", view.clone()),
        ("ps/mcp", metadata("https://blob.invalid/get")),
    ] {
        let (st, body) = video(a, path, body).await;
        assert_eq!(
            (st, &body["error"]["code"]),
            (403, &json!("codex_video_disabled")),
            "{path}"
        );
    }
    // `/v1/files` also carries audio, which stays available.
    let uploads = file_upload_hits.load(Ordering::SeqCst);
    for (name, mime, status) in [
        ("clip.MP4", "application/octet-stream", 403),
        ("clip", "video/webm", 403),
        ("voice.webm", "audio/webm", 200),
        ("a.wav", "application/octet-stream", 200),
    ] {
        let sent = app
            .clone()
            .oneshot(
                Request::post("/v1/files")
                    .header("x-api-key", a)
                    .header(header::CONTENT_TYPE, mime)
                    .header("x-kin-file-name", name)
                    .body(Body::from("RIFF"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sent.status().as_u16(), status, "{name} {mime}");
    }
    assert_eq!(file_upload_hits.load(Ordering::SeqCst), uploads + 2);
    let (st, confirmed) = video(a, uploaded, json!({"extension": true})).await;
    assert_eq!(st, 200, "{confirmed}");
    set_media(json!({"video": true}));
    for (key, body) in [
        (b, view.clone()),
        (a, metadata("https://blob.invalid/other")),
    ] {
        assert_eq!(video(key, "ps/mcp", body).await.0, 404);
    }
    let (st, viewed) = video(a, "ps/mcp", view.clone()).await;
    assert_eq!((st, &viewed["id"]), (200, &json!("v")), "{viewed}");
    let (st, meta) = video(a, "ps/mcp", metadata("https://blob.invalid/get")).await;
    assert_eq!((st, &meta["id"]), (200, &json!(7)), "{meta}");
    let (st, pong) = video(
        a,
        "ps/mcp",
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!((st, &pong["result"]), (200, &json!({})));
    let notice = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert_eq!(video(a, "ps/mcp", notice).await.0, 202);
    {
        let seen = video_ops.lock().unwrap();
        let ops: Vec<_> = seen.iter().map(|(op, _, _)| op.as_str()).collect();
        assert_eq!(ops, ["create", "confirm", "mcp", "mcp"]);
        assert!(seen.iter().all(|(_, account, _)| *account == owner));
        assert!(seen[0].2.get("codex_thread_id").is_none());
        assert_eq!(
            seen[1].2,
            json!({"file_id": "file_video_1", "confirm": {"extension": true}})
        );
    }
    let huge = json!({"jsonrpc": "2.0", "id": "huge", "method": "tools/list"});
    let (st, cut) = video(a, "ps/mcp", huge).await;
    assert_eq!(
        (st, &cut["error"]["code"]),
        (502, &json!("upstream_invalid_body")),
        "an oversized reply must not pass as truncated JSON"
    );

    // C3) A slot re-bound to another login no longer holds the files, whether the kernel or the
    //     fleet snapshot notices first. Nothing may be sent for the new account.
    let reference = |file: &str| {
        let app = app.clone();
        let body = json!({"model": "gpt-5.4", "stream": false, "input": [
            {"role": "user", "content": [{"type": "input_file", "file_id": file}]}]});
        async move {
            let (status, _, body) = resp_json_and_status(
                app.oneshot(
                    Request::post("/v1/responses")
                        .header("x-api-key", "sk-tenant-a")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await;
            (status.as_u16(), body)
        }
    };
    let swap_logins = |suffix: &str| {
        for vm in slots.vms.lock().unwrap().iter_mut() {
            let mut next = (**vm).clone();
            let slot = next.vm_id.trim_start_matches("vm-").to_owned();
            next.account_id = Some(format!("acct-{slot}{suffix}").into());
            *vm = Arc::new(next);
        }
    };
    let before = (
        video_ops.lock().unwrap().len(),
        responses_accounts.lock().unwrap().len(),
    );
    for kernel_first in [true, false] {
        if kernel_first {
            rebound.store(1, Ordering::SeqCst);
        } else {
            swap_logins("-new");
        }
        for (path, body) in [(uploaded, json!({})), ("ps/mcp", view.clone())] {
            let (st, body) = video(a, path, body).await;
            assert_eq!(st, 404, "kernel_first={kernel_first}: {body}");
            assert_eq!(body["error"]["code"], "video_file_unavailable");
        }
        for file in ["file_audio_1", "file_video_1"] {
            let (st, body) = reference(file).await;
            assert_eq!(st, 404, "kernel_first={kernel_first} {file}: {body}");
            assert_eq!(body["error"]["code"], "file_unavailable");
        }
        rebound.store(0, Ordering::SeqCst);
        swap_logins("");
    }
    assert_eq!(
        before,
        (
            video_ops.lock().unwrap().len(),
            responses_accounts.lock().unwrap().len()
        ),
        "a re-bound slot must not receive the old login's files"
    );
    assert_eq!(video(a, "ps/mcp", view.clone()).await.0, 200);
    assert_eq!(reference("file_audio_1").await.0, 200);

    // C3b) An ID this key has no record of may be another key's file whose record was lost, so no
    //      spelling of it may reach a Codex account. The same goes for image edits.
    let post = |path: &'static str, key: &'static str, body: Value| {
        let app = app.clone();
        async move {
            let (status, _, body) = resp_json_and_status(
                app.oneshot(
                    Request::post(path)
                        .header("x-api-key", key)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await;
            (status.as_u16(), body)
        }
    };
    let turn = |part: Value| {
        json!({"model": "gpt-5.4", "stream": false,
            "input": [{"role": "user", "content": [part]}]})
    };
    let edit = |image: Value| json!({"model": "gpt-image-2", "prompt": "edit", "images": [image]});
    let sent = || {
        (
            video_ops.lock().unwrap().len(),
            responses_accounts.lock().unwrap().len(),
        )
    };
    let before = sent();
    let unknown = [
        (
            "/v1/responses",
            turn(json!({"type": "input_file", "file_id": "file_lost"})),
        ),
        (
            "/v1/responses",
            turn(json!({"type": "input_image", "image_url": "SEDIMENT://file_lost"})),
        ),
        (
            "/v1/responses",
            turn(json!({"type": "input_image", "image_url": {"file_id": "file_lost"}})),
        ),
        (
            "/v1/responses",
            json!({"type": "response.create",
            "response": turn(json!({"type": "input_audio", "file_id": "file_lost"}))}),
        ),
        (
            "/v1/responses",
            json!({"model": "gpt-5.4", "stream": false, "input": "hi",
            "tools": [{"type": "code_interpreter", "container": {"type": "auto", "file_ids": ["file_lost"]}}]}),
        ),
        (
            "/v1/chat/completions",
            json!({"model": "gpt-5.4", "stream": false, "messages": [
            {"role": "user", "content": [{"type": "file", "file": {"file_id": "file_lost"}}]}]}),
        ),
        (
            "/v1/messages",
            json!({"model": "gpt-5.4", "stream": false, "max_tokens": 16, "messages": [
            {"role": "user", "content": [
                {"type": "document", "source": {"type": "file", "file_id": "file_lost"}}]}]}),
        ),
        // An image model on `/v1/responses` is bridged to an image edit.
        (
            "/v1/responses",
            json!({"model": "gpt-image-2", "stream": false, "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "edit"},
                {"type": "input_image", "file_id": "file_lost"}]}]}),
        ),
        ("/v1/images/edits", edit(json!({"file_id": "file_lost"}))),
        (
            "/v1/images/edits",
            edit(json!({"image_url": "Sediment://file_lost"})),
        ),
    ];
    for (path, body) in unknown {
        let shown = body.to_string();
        let (st, reply) = post(path, a, body).await;
        assert_eq!(st, 404, "{path} {shown}: {reply}");
        assert!(reply.to_string().contains("upload it again"), "{reply}");
    }
    let (st, reply) = post(
        "/v1/images/edits",
        b,
        edit(json!({"file_id": "file_audio_1"})),
    )
    .await;
    assert_eq!(
        (st, &reply["error"]["code"]),
        (403, &json!("file_access_denied"))
    );
    assert_eq!(sent(), before, "refused references must not reach a kernel");

    // Known files keep working on their own login only.
    apply_cfg(5, b_first);
    let own = edit(json!({"file_id": "file_audio_1"}));
    let (st, reply) = post("/v1/images/edits", a, own.clone()).await;
    assert_eq!(st, 200, "{reply}");
    assert_eq!(
        *video_ops.lock().unwrap().last().unwrap(),
        (
            "images_edit".to_owned(),
            "vm-codex-a".to_owned(),
            json!({"bound": true, "images": [{"file_id": "file_audio_1"}]})
        )
    );
    let before = sent();
    rebound.store(1, Ordering::SeqCst);
    let (st, reply) = post("/v1/images/edits", a, own).await;
    assert_eq!(
        (st, &reply["error"]["code"]),
        (404, &json!("file_unavailable"))
    );
    rebound.store(0, Ordering::SeqCst);
    assert_eq!(sent(), before);
    let (st, reply) = post(
        "/v1/images/edits",
        a,
        edit(json!({"image_url": "data:image/png;base64,iVBORw0KGgo="})),
    )
    .await;
    assert_eq!(st, 200, "{reply}");
    assert_eq!(video_ops.lock().unwrap().last().unwrap().2["bound"], false);

    // C4) Failed video requests must not count as successes: earlier text failures stay recorded.
    let slot_keys = ["codex_vm:vm-codex-a", "codex_vm:vm-codex-b"];
    for key in slot_keys {
        let acquire = serde_json::from_value(json!({
            "request_id": key, "session_id": key, "origin_pool_id": "__virtual_codex__",
            "model": "gpt-5.4-failing", "model_family": "openai",
            "api_key_scope": {"allowed_pool_ids": ["__virtual_codex__"], "allowed_node_keys": [key]},
        }))
        .unwrap();
        let lease = engine.acquire(acquire).await.unwrap();
        assert_eq!(lease.selected_node.node_key, key);
        engine.release(scheduler_proto::ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: scheduler_proto::ReleaseOutcome::Error,
            http_status: Some(504),
            error_class: Some(scheduler_proto::ErrorClass::Timeout),
            ..Default::default()
        });
    }
    let failures = || slot_keys.map(|key| engine.node_health_snapshot(key).3);
    assert_eq!(failures(), [1, 1]);
    for status in [400, 402, 403, 429, 500] {
        let (st, body) = video(a, "files", create(&format!("denied-{status}"))).await;
        assert_eq!(st, status, "{body}");
        assert_eq!(failures(), [1, 1], "after upstream {status}");
    }
    advertise_caps.store(false, Ordering::SeqCst);
    codex_client.invalidate_capability_cache();
    assert_eq!(video(a, "files", create("clip.mp4")).await.0, 501);
    assert_eq!(failures(), [1, 1], "after a kernel without video support");
    let upload = json!({"file_name": "a.wav", "content_base64": "UklGRg=="});
    let (st, body) = post("/v1/files", a, upload).await;
    assert_eq!(
        (st, &body["error"]["code"]),
        (501, &json!("codex_kernel_capability_unsupported"))
    );
    assert_eq!(failures(), [1, 1], "after a kernel without file uploads");
    advertise_caps.store(true, Ordering::SeqCst);
    codex_client.invalidate_capability_cache();

    // C5) A video created from a conversation goes to the account that conversation runs on, even
    //     when another one is preferred by now. Without a known thread the preferred one is used.
    apply_cfg(6, a_first);
    let mut talk = turn(json!({"type": "input_text", "text": "Look at my clip."}));
    talk["tools"] = json!([{"type": "function", "name": "get_metadata",
        "parameters": {"type": "object", "properties": {}}}]);
    let (st, _, reply) = resp_json_and_status(
        app.clone()
            .oneshot(
                Request::post("/v1/responses")
                    .header("x-api-key", a)
                    .header("session-id", "conversation-1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(talk.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(
        responses_accounts.lock().unwrap().last().unwrap(),
        "vm-codex-a"
    );
    apply_cfg(7, b_first);
    for (thread, account) in [
        ("conversation-1", "vm-codex-a"),
        ("conversation-2", "vm-codex-b"),
    ] {
        let mut body = create("clip.mp4");
        body["codex_thread_id"] = json!(thread);
        let (st, reply) = video(a, "files", body).await;
        assert_eq!(st, 200, "{reply}");
        assert_eq!(video_ops.lock().unwrap().last().unwrap().1, account);
    }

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
                // Raw UTF-8: this route forwards the header without decoding it first.
                .header(
                    "x-codex-turn-metadata",
                    HeaderValue::from_bytes(
                        r#"{"sandbox":"none","workspaces":{"/srv/主仓":{"has_changes":true}}}"#
                            .as_bytes(),
                    )
                    .unwrap(),
                )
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

    // With voice calls off no new call starts; the open one keeps its sideband and can hang up.
    set_media(json!({"live": false}));
    let new_call = || {
        app.clone().oneshot(
            Request::post("/v1/realtime/calls?intent=quicksilver&architecture=avas")
                .header("x-api-key", "sk-tenant-a")
                .header(header::CONTENT_TYPE, "application/sdp")
                .body(Body::from("v=0\r\ns=offer\r\n"))
                .unwrap(),
        )
    };
    let (st, _, body) = resp_json_and_status(new_call().await.unwrap()).await;
    assert_eq!(
        (st, &body["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("codex_live_disabled"))
    );
    assert_eq!(realtime_create_hits.load(Ordering::SeqCst), 1);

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

    set_media(json!({"live": true}));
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
    set_media(json!({"live": false}));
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
        .clone()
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

    // Steering a call is logged, whether or not the upstream takes it.
    let steering: Vec<_> = {
        let rows = rows.0.lock().unwrap();
        let live = rows.iter().filter(|(model, ..)| model.starts_with("live."));
        live.map(|(model, status, cost)| (model.clone(), *status, *cost))
            .collect()
    };
    let row = |model: &str, status| (model.to_owned(), status, Some(0.0));
    assert_eq!(
        steering,
        [
            row("live.hangup", 403),
            row("live.sideband", 403),
            row("live.sideband", 101),
            row("live.sideband", 410),
            row("live.hangup", 404),
            row("live.hangup", 200),
            row("live.hangup", 404),
        ]
    );

    // Key isolation covers call create, its sideband and the video tools' `_meta`.
    for isolated in [false, true] {
        *slots.routing.lock().unwrap() = Arc::new(RoutingSnapshot {
            raw: json!({"codex": {"session_isolation_by_key": isolated}}),
            ..Default::default()
        });
        realtime_sessions.lock().unwrap().clear();
        let mut sessions = Vec::new();
        // A sideband either belongs to the call its client just created and repeats that
        // client's session, or joins an existing call and names it by its upstream ID.
        for (key, existing) in [(a, false), (a, true), (b, false), (b, true)] {
            let created = app
                .clone()
                .oneshot(
                    Request::post("/v1/realtime/calls?intent=quicksilver&architecture=avas")
                        .header("x-api-key", key)
                        .header("session-id", "fixed-session")
                        .header("x-session-id", "fixed-session")
                        .header("voice-session-id", "fixed-voice")
                        .header(header::CONTENT_TYPE, "application/sdp")
                        .body(Body::from("v=0\r\ns=offer\r\n"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(created.status(), StatusCode::CREATED);
            let call = created.headers()["x-kin-realtime-call-id"]
                .to_str()
                .unwrap();
            let (uri, x_session) = if existing {
                (format!("/v1/realtime?call_id={call}"), call)
            } else {
                (format!("/v1/realtime/calls/{call}"), "fixed-session")
            };
            let sideband = app
                .clone()
                .oneshot(
                    Request::get(uri)
                        .header("x-api-key", key)
                        .header("session-id", "fixed-session")
                        .header("x-session-id", x_session)
                        .header("voice-session-id", "fixed-voice")
                        .header(header::UPGRADE, "websocket")
                        .header(header::CONNECTION, "Upgrade")
                        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                        .header(header::SEC_WEBSOCKET_VERSION, "13")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(sideband.status(), StatusCode::GONE);
            let sent = std::mem::take(&mut *realtime_sessions.lock().unwrap());
            let [create_sent, sideband_sent] = &sent[..] else {
                panic!("{sent:?}")
            };
            assert_eq!(create_sent[0], create_sent[1], "one session, one ID");
            assert_eq!(create_sent[2].as_deref(), Some("fixed-voice"));
            if existing {
                assert_eq!(sideband_sent[0], create_sent[0]);
                assert_eq!(sideband_sent[1].as_deref(), Some(call));
                assert_eq!(sideband_sent[2], create_sent[2]);
            } else {
                assert_eq!(sideband_sent, create_sent);
            }
            sessions.push(create_sent[1].clone().unwrap());
        }
        assert_eq!(sessions[0], sessions[1], "one key keeps its session");
        assert_eq!(sessions[2], sessions[3], "one key keeps its session");
        assert_eq!(sessions[0] != sessions[2], isolated);
        assert_eq!(sessions[0] == "fixed-session", !isolated);

        assert_eq!(video(a, "files", create("clip.mp4")).await.0, 200);
        assert_eq!(video(a, uploaded, json!({})).await.0, 200);
        let mut call = view.clone();
        call["params"]["_meta"] = json!({"threadId": "fixed-thread"});
        let (st, reply) = video(a, "ps/mcp", call).await;
        assert_eq!(st, 200, "{reply}");
        let forwarded = video_ops.lock().unwrap().last().unwrap().2.to_string();
        assert!(forwarded.contains("threadId"), "{forwarded}");
        assert_eq!(forwarded.contains("fixed-thread"), !isolated, "{forwarded}");
    }

    gw_task.abort();
    kernel_srv.abort();
}

#[cfg(unix)]
pub(crate) async fn responses_ws_contract_binary_1003_queue_32_interrupt_and_replay_without_postgres()
 {
    use axum::routing::post;
    use gateway_store::{AuthStoreConfig, GatewayAuthStore};
    use hyper_util::rt::TokioIo;
    use std::sync::Mutex;

    let tmp = TempDir::new("ws-contract-nopg");
    let data_dir = tmp.path.join("data");
    let run_dir = data_dir.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let routing_path = tmp.path.join("routing.json");
    fs::write(&routing_path, r#"{"websocket":{"enabled":true}}"#).unwrap();
    let routing_live = routing_path.clone();

    // Mock UDS Codex kernel: normal turns complete immediately, turns with "HOLD_STREAM" hold
    // open so we can exercise mid-stream `response.interrupt` cancellation and queue overflow (32).
    let codex_sock = run_dir.join("codex-kernel.sock");
    let vms = tmp.path.join("vms");
    fs::create_dir_all(&vms).unwrap();
    fs::write(
        vms.join("cvm1.json"),
        json!({
            "id":"cvm1", "account_type":"codex", "status":"running", "schedulable":true,
            "kernel_socket":&codex_sock, "codex":{"chatgpt_account_id":"acct-ws-contract"}
        })
        .to_string(),
    )
    .unwrap();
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
        ..Default::default()
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
        Some(dp),
    );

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
            assert_ne!(v["type"], "error", "implicit continuation rejected: {v}");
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

    // Codex can replace history on a live socket after summarizing on another socket.
    // Keep the upgrade window fixed and inspect the actual requests to the mock kernel.
    {
        let thread = uuid::Uuid::new_v4().to_string();
        let (gw_task, mut tcp) = open_raw_responses_ws_with_headers(
            ws_state.clone(),
            &raw_key,
            &format!("x-codex-window-id: {thread}:0\r\n"),
        )
        .await;
        let full = |text: &str| {
            json!([
                {"type":"additional_tools","role":"developer","tools":[]},
                {"type":"message","role":"developer","content":"Be concise"},
                {"type":"message","role":"user","content":[{"type":"input_text","text":text}]}
            ])
        };
        let mut cache_key = None;
        for (window, input) in [
            (0, full("before_compact")),
            (1, full("summary_one")),
            (1, json!("follow_up_one")),
            (2, full("summary_two")),
            (2, json!("follow_up_two")),
        ] {
            let frame = json!({
                "type":"response.create","model":"gpt-5.4","prompt_cache_key":thread,
                "client_metadata":{"thread_id":thread,"session_id":thread,
                    "x-codex-window-id":format!("{thread}:{window}")},
                "input":input
            });
            rfc6455_write_masked_text(&mut tcp, &frame.to_string()).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event: Value =
                        serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
                    assert_ne!(event["type"], "error", "{event}");
                    if event["type"] == "response.completed" {
                        break;
                    }
                }
            })
            .await
            .expect("missing response.completed");
            let bodies = captured_bodies.lock().unwrap();
            let sent = &bodies.last().unwrap()["body"];
            let key = sent["prompt_cache_key"].as_str().unwrap();
            assert_eq!(
                cache_key.get_or_insert_with(|| key.to_owned()).as_str(),
                key
            );
            let text = sent["input"].to_string();
            let marker = ["before_compact", "summary_one", "summary_two"][window];
            assert_eq!(text.matches(marker).count(), 1, "{text}");
            assert_eq!(text.contains("before_compact"), window == 0);
            assert_eq!(text.contains("summary_one"), window == 1);
            assert_eq!(text.contains("follow_up_one"), input == "follow_up_one");
            assert_eq!(text.contains("follow_up_two"), input == "follow_up_two");
        }
        gw_task.abort();
    }

    // 4. Workspace metadata in the upgrade header and in the frame. The switch is read again on
    //    every turn, so a saved setting reaches a connection that is already open.
    {
        let turn = json!({"sandbox": "none", "workspaces": {"/srv/secret-repo": {
            "associated_remote_urls": {"origin": "https://example.invalid/secret-repo"},
            "latest_git_commit_hash": "c0ffee",
            "has_changes": true
        }}})
        .to_string();
        let (gw_task, mut tcp) = open_raw_responses_ws_with_headers(
            ws_state.clone(),
            &raw_key,
            &format!("x-codex-turn-metadata: {turn}\r\n"),
        )
        .await;
        let fleet = Arc::clone(&ws_state.dataplane.as_ref().unwrap().fleet_store);
        for enabled in [false, true] {
            let routing = json!({
                "websocket": {"enabled": true},
                "codex": {
                    "client_features": {"enabled": true},
                    "workspace_privacy": {"enabled": enabled}
                }
            });
            fs::write(&routing_live, routing.to_string()).unwrap();
            fleet.reload_routing_now();
            rfc6455_write_masked_text(
                &mut tcp,
                &json!({
                    "type": "response.create", "model": "gpt-5.4", "input": "workspace turn",
                    "client_metadata": {"x-codex-turn-metadata": turn}
                })
                .to_string(),
            )
            .await;
            loop {
                let v: Value =
                    serde_json::from_str(&rfc6455_read_server_text(&mut tcp).await).unwrap();
                assert_ne!(v["type"], "error", "{v}");
                if v["type"] == "response.completed" {
                    break;
                }
            }
            let bodies = captured_bodies.lock().unwrap();
            let sent = bodies.last().unwrap();
            for copy in [
                &sent["headers"]["x-codex-turn-metadata"],
                &sent["body"]["client_metadata"]["x-codex-turn-metadata"],
            ] {
                let copy = copy.as_str().unwrap();
                assert!(copy.contains("sandbox"));
                for field in [
                    "workspaces",
                    "secret-repo",
                    "latest_git_commit_hash",
                    "has_changes",
                ] {
                    assert_eq!(copy.contains(field), !enabled, "{field}: {copy}");
                }
            }
        }
        gw_task.abort();
    }

    codex_task.abort();
}

pub(crate) async fn ws_responses_cancel_forwards_upstream_terminal_usage_and_bills() {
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
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
            account_id: Some(CompactString::const_new("acct-ws-cancel")),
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
        Some(dp),
    );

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
        assert_ne!(
            frame["type"], "error",
            "post-cancel continuation rejected: {frame}"
        );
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

/// Every media operation leaves one row, only a successful `video_view` or live call is charged,
/// and no row or debug record holds a signed URL.
#[cfg(unix)]
pub(crate) async fn codex_media_rows_charges_and_request_holds_e2e() {
    use axum::extract::Path;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use std::sync::Mutex;
    use tokio::sync::Notify;

    let Some(pg) = TestPg::open("media_billing").await else {
        return;
    };
    let tmp = TempDir::new("media-billing");
    let run_dir = tmp.path.join("vms/run");
    let routing_file = tmp.path.join("routing.json");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(tmp.path.join("data")).unwrap();
    fs::write(run_dir.join("codex-shared-kernel.token"), "tok\n").unwrap();
    fs::write(
        &routing_file,
        r#"{"claude_code_only":false,"codex":{"media_prices":{"video_view":0.02}}}"#,
    )
    .unwrap();
    fs::write(
        tmp.path.join("vms/cvm.json"),
        json!({"id": "cvm", "account_type": "codex",
            "codex": {"chatgpt_account_id": "acct_media", "plan_type": "plus"}})
        .to_string(),
    )
    .unwrap();

    // Kernel: the JSON-RPC id picks the reply, and a "slow" one waits for `resume`.
    let hits: Arc<Mutex<Vec<String>>> = Arc::default();
    let resume = Arc::new(Notify::new());
    let ops = {
        let (hits, resume) = (Arc::clone(&hits), Arc::clone(&resume));
        move |Path((_, op)): Path<(String, String)>, Json(envelope): Json<Value>| async move {
            let id = envelope["body"]["id"].clone();
            hits.lock().unwrap().push(format!("{op}:{id}"));
            if id.as_str().is_some_and(|id| id.starts_with("slow")) {
                resume.notified().await;
            }
            let reply = match (op.as_str(), id.as_str()) {
                ("video_create", _) => {
                    json!({"file_id": "file_v", "upload_url": "https://blob.invalid/put?sig=s"})
                }
                ("video_confirm", _) => {
                    json!({"status": "success", "download_url": "https://blob.invalid/get?sig=s"})
                }
                (_, Some("rpc-error")) => json!({"jsonrpc": "2.0", "id": id, "error":
                    {"code": -32000, "message": "https://blob.invalid/get?sig=s"}}),
                (_, Some("tool-error")) => {
                    json!({"jsonrpc": "2.0", "id": id, "result": {"isError": true, "content": []}})
                }
                (_, Some("denied")) => {
                    let body = json!({"error": {"code": "https://blob.invalid/get?sig=s"}});
                    return (StatusCode::FORBIDDEN, Json(body));
                }
                _ => json!({"jsonrpc": "2.0", "id": id, "result": {"content": []}}),
            };
            (StatusCode::OK, Json(reply))
        }
    };
    let kernel = Router::new()
        .route(
            "/internal/v1/describe",
            get(|| async {
                Json(json!({"abi": 2, "kernel": "kin-codex-kernel", "capabilities":
                    ["responses", "files_upload", "realtime_calls", "video_files_v1", "video_mcp_v1"]}))
            }),
        )
        .route(
            "/internal/v1/accounts",
            get(|| async {
                Json(json!({"accounts": [
                    {"ref": "cvm", "env_generation": 1, "binding_generation": 7}]}))
            }),
        )
        .route("/internal/v1/accounts/{acct}/ops/{op}", post(ops))
        .fallback(|req: axum::extract::Request| async move {
            let path = req.uri().path();
            if path.ends_with("/files") {
                Json(json!({"file_id": "file_a", "download_url": "https://blob.invalid/a?sig=s"}))
                    .into_response()
            } else if path.ends_with("/realtime/calls") {
                let headers = [("x-kin-realtime-call-id", "rtc_media")];
                (StatusCode::CREATED, headers, "v=0\r\n").into_response()
            } else if path.ends_with("/hangup") {
                Json(json!({"ok": true})).into_response()
            } else if path.ends_with("/sideband") {
                let headers = [
                    ("upgrade", "websocket"),
                    ("connection", "Upgrade"),
                    ("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
                ];
                (StatusCode::SWITCHING_PROTOCOLS, headers).into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        });
    let listener =
        tokio::net::UnixListener::bind(run_dir.join("codex-shared-kernel.sock")).unwrap();
    let kernel = tokio::spawn(async move { axum::serve(listener, kernel).await });

    let key = "sk-media-billing";
    seed_e2e_pg(&pg.pool, key, "http://127.0.0.1:1").await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "DELETE FROM api_key_pool_bindings;
         UPDATE groups SET rate_multiplier=1.5;
         UPDATE api_keys SET quota=10, quota_requests=50, group_type='openai';",
    )
    .await
    .unwrap();

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.join("data"),
        routing_file,
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        external_topology: true,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired.stop_background_jobs();
    wired.store.runtime_view.refresh_files_now();
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-media"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("codex_vm:cvm"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("cvm"),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("codex_vm:cvm"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("cvm"),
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
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(wired.dataplane.clone()),
    ));

    let send = |path: &str, mime: &str, body: String| {
        let request = Request::post(path)
            .header("x-api-key", key)
            .header("x-kin-log", "debug")
            .header("x-kin-file-name", "a.wav")
            .header(header::CONTENT_TYPE, mime)
            .body(Body::from(body))
            .unwrap();
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap() }
    };
    let status = |path: &'static str, body: Value| {
        let sent = send(
            &format!("/v1/openai/backend-api/{path}"),
            "application/json",
            body.to_string(),
        );
        async move { sent.await.status().as_u16() }
    };
    let tool = |id: &str, name: &str, arguments: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": format!("video_understanding.{name}"), "arguments": arguments}})
    };
    let view = |id: &str| tool(id, "video_view", json!({"source_ref": "sediment://file_v"}));
    let method = |id: &str, method: &str| json!({"jsonrpc": "2.0", "id": id, "method": method});
    // (requests used, USD used, units held)
    let usage = || async {
        wired.flush_scheduler_and_observability().await;
        let row = db
            .query_one(
                "SELECT quota_requests_used, quota_used,
                        (SELECT count(*) FROM request_quota_holds WHERE terminal_delta IS NULL)
                 FROM api_keys WHERE id='ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        (
            row.get::<_, i64>(0),
            (row.get::<_, f64>(1) * 1e6).round() / 1e6,
            row.get::<_, i64>(2),
        )
    };
    // Charges and refunds settle in the background.
    let settles_at = |want: (i64, f64, i64)| async move {
        let mut seen = usage().await;
        for _ in 0..100 {
            if seen == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            seen = usage().await;
        }
        assert_eq!(seen, want, "(requests, usd, held)");
    };

    // Helpers around the billable call cost nothing and use no request.
    assert_eq!(
        status("files", json!({"file_name": "a.mp4", "file_size": 9})).await,
        200
    );
    assert_eq!(status("files/file_v/uploaded", json!({})).await, 200);
    let metadata = json!({"path":
        {"file_id": "file_v", "download_url": "https://blob.invalid/get?sig=s"}});
    assert_eq!(
        status("ps/mcp", tool("m", "get_metadata", metadata)).await,
        200
    );
    assert_eq!(status("ps/mcp", method("i", "initialize")).await, 200);
    assert_eq!(status("ps/mcp", method("l", "tools/list")).await, 200);
    assert_eq!(status("ps/mcp", method("p", "ping")).await, 200);
    let uploaded = send("/v1/files", "audio/wav", "RIFF".into()).await;
    assert_eq!(uploaded.status(), 200);
    settles_at((0, 0.0, 0)).await;

    // 0.02 USD at the group's 1.5 multiplier.
    assert_eq!(status("ps/mcp", view("ok")).await, 200);
    settles_at((1, 0.03, 0)).await;

    // A failed tool keeps its HTTP status, costs nothing and gives the request back.
    assert_eq!(status("ps/mcp", view("rpc-error")).await, 200);
    assert_eq!(status("ps/mcp", view("tool-error")).await, 200);
    assert_eq!(status("ps/mcp", view("denied")).await, 403);
    settles_at((1, 0.03, 0)).await;

    // Unpriced calls still use a request; only the call itself does, not its hangup.
    let call = send("/v1/realtime/calls", "application/sdp", "v=0\r\n".into()).await;
    assert_eq!(call.status(), 201);
    settles_at((2, 0.03, 0)).await;
    let hangup = send(
        "/v1/realtime/calls/rtc_media/hangup",
        "application/json",
        String::new(),
    )
    .await;
    assert_eq!(hangup.status(), 200);

    // The client leaves while the upstream is still working.
    for body in [view("slow-view"), method("slow-list", "tools/list")] {
        let hit = format!("video_mcp:{}", body["id"]);
        let leaving = tokio::spawn(status("ps/mcp", body));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !hits.lock().unwrap().contains(&hit) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the operation reaches the kernel");
        leaving.abort();
        let _ = leaving.await;
        resume.notify_one();
    }
    settles_at((2, 0.03, 0)).await;

    let mut rows = Vec::new();
    for _ in 0..100 {
        let _ = wired.store.logs.flush_one_batch().await;
        rows = db
            .query(
                "SELECT model, via, status, error_code, total_cost, actual_cost, price_source,
                        pricing_model, account_id, attempt_count, final_state
                 FROM usage_logs ORDER BY created_at, id",
                &[],
            )
            .await
            .unwrap();
        if rows.len() == 14 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (list, video, mcp) = (
        "video_understanding.tools_list",
        "video_understanding.video_view",
        "codex-video",
    );
    // model, via, status, error, total and charged USD
    type Row<'a> = (&'a str, &'a str, i32, Option<&'a str>, f64, f64);
    let mut want: Vec<Row> = vec![
        ("files.create", mcp, 200, None, 0.0, 0.0),
        ("files.confirm", mcp, 200, None, 0.0, 0.0),
        ("video_understanding.get_metadata", mcp, 200, None, 0.0, 0.0),
        ("video_understanding.initialize", mcp, 200, None, 0.0, 0.0),
        (list, mcp, 200, None, 0.0, 0.0),
        ("files.upload", "codex-files", 200, None, 0.0, 0.0),
        (video, mcp, 200, None, 0.02, 0.03),
        (video, mcp, 502, Some("mcp_error"), 0.0, 0.0),
        (video, mcp, 502, Some("mcp_tool_error"), 0.0, 0.0),
        (video, mcp, 403, Some("video_request_failed"), 0.0, 0.0),
        ("gpt-realtime", "codex-live", 201, None, 0.0, 0.0),
        ("live.hangup", "codex-live", 200, None, 0.0, 0.0),
        (video, mcp, 499, Some("client_cancelled"), 0.0, 0.0),
        (list, mcp, 499, Some("client_cancelled"), 0.0, 0.0),
    ];
    let mut seen: Vec<Row> = rows
        .iter()
        .map(|row| {
            assert_eq!(row.get::<_, &str>("price_source"), "media_per_call");
            assert_eq!(
                row.get::<_, &str>("pricing_model"),
                row.get::<_, &str>("model")
            );
            assert_eq!(row.get::<_, &str>("account_id"), "acct_media");
            assert_eq!(row.get::<_, i32>("attempt_count"), 1);
            let cancelled = row.get::<_, i32>("status") == 499;
            assert_eq!(row.get::<_, &str>("final_state") == "cancelled", cancelled);
            (
                row.get("model"),
                row.get("via"),
                row.get("status"),
                row.get("error_code"),
                row.get("total_cost"),
                row.get("actual_cost"),
            )
        })
        .collect();
    for rows in [&mut want, &mut seen] {
        rows.sort_by(|a, b| a.partial_cmp(b).unwrap());
    }
    assert_eq!(seen, want);

    let stored: Vec<String> = db
        .query(
            "SELECT to_jsonb(u)::text FROM usage_logs u
             UNION ALL SELECT record_json FROM request_log_debug",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(stored.len() > rows.len(), "debug records are written too");
    for record in stored {
        assert!(!record.contains("blob.invalid"), "{record}");
    }

    // A call that used up the key can still be joined and hung up, by that key and only it.
    fs::write(
        &cfg.routing_file,
        r#"{"claude_code_only":false,"codex":{"media_prices":{"live_call":0.02}}}"#,
    )
    .unwrap();
    wired.store.runtime_view.refresh_files_now();
    let other = "sk-media-other";
    let secret = gateway_store::resolve_api_key_hash_secret(None);
    db.execute(
        "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, group_id,
                               group_type, quota_requests, quota_requests_used)
         VALUES ('ak_other', 'other', 'sk-other-redacted', $1, 'active', 4, 1, 'openai', 1, 1)",
        &[&gateway_store::hmac_sha256_hex(
            secret.as_bytes(),
            other.as_bytes(),
        )],
    )
    .await
    .unwrap();
    let set_key = |columns: &'static str| {
        let (db, cache) = (&db, &wired.store.cache);
        async move {
            let sql = format!("UPDATE api_keys SET {columns} WHERE id='ak_e2e_1'");
            db.batch_execute(&sql).await.unwrap();
            cache.invalidate_prefixes(&["apikey:".into()], Some("media"));
        }
    };
    let steer = |key: &'static str, call: &'static str, hangup: bool| {
        let path = format!("/v1/realtime/calls/{call}");
        let request = if hangup {
            Request::post(format!("{path}/hangup"))
        } else {
            Request::get(path)
                .header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "Upgrade")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
        };
        let request = request.header("x-api-key", key).body(Body::empty());
        let app = app.clone();
        async move {
            let (status, _, body) =
                resp_json_and_status(app.oneshot(request.unwrap()).await.unwrap()).await;
            let code = body["error"]["code"].as_str().unwrap_or_default();
            (status.as_u16(), code.to_owned())
        }
    };
    let refused = |status: u16, code: &str| (status, code.to_owned());
    for (limit, code) in [
        (
            "quota=0, quota_requests=quota_requests_used+1",
            "api_key_quota_exhausted",
        ),
        ("quota=quota_used+0.03, quota_requests=0", "quota_exhausted"),
        (
            "quota=0, quota_requests=0, rate_limit_5h=0.03, usage_5h=0, window_5h_start=NULL",
            "rate_limit_exceeded",
        ),
    ] {
        set_key("status='active'").await;
        set_key(limit).await;
        let (requests, usd, _) = usage().await;
        let start = || send("/v1/realtime/calls", "application/sdp", "v=0\r\n".into());
        assert_eq!(start().await.status(), 201, "{code}");
        settles_at((requests + 1, ((usd + 0.03) * 1e6).round() / 1e6, 0)).await;

        let (status, _, body) = resp_json_and_status(start().await).await;
        assert_eq!(
            (status.as_u16(), &body["error"]["code"]),
            (429, &json!(code))
        );
        for hangup in [false, true] {
            assert_eq!(steer(key, "rtc_unknown", hangup).await, refused(429, code));
            assert_eq!(
                steer(other, "rtc_media", hangup).await,
                refused(429, "api_key_quota_exhausted")
            );
        }
        // Being used up hides neither a disabled key nor an expired one.
        if code == "api_key_quota_exhausted" {
            set_key("expires_at='2020-01-01T00:00:00.000Z'").await;
            assert_eq!(
                steer(key, "rtc_media", true).await,
                refused(403, "api_key_expired")
            );
            set_key("expires_at=NULL, status='disabled'").await;
            assert_eq!(
                steer(key, "rtc_media", true).await,
                refused(403, "api_key_disabled")
            );
            set_key("status='quota_exhausted'").await;
        }
        assert_eq!(steer(key, "rtc_media", false).await.0, 101, "{code}");
        assert_eq!(steer(key, "rtc_media", true).await.0, 200, "{code}");
        // Hung up, it is no longer a call of this key.
        assert_eq!(steer(key, "rtc_media", true).await, refused(429, code));
    }

    kernel.abort();
    drop(db);
    pg.cleanup().await;
}
