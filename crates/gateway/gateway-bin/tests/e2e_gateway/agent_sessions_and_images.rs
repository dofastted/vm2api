use super::fixtures::TempDir;
use super::fixtures::http::resp_json_and_status;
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
use gateway_store::{AuthStore, FleetSnapshotStore, LogSink};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tower::ServiceExt;

/// Regression tests for `POST /v1/agent/sessions` blind cross-slot replay prevention:
/// 1. Post-2xx HTTP header `AgentSessionStreamEvent::Error` must NOT replay onto slot 2.
/// 2. Post-send request stream reset (before response headers) must NOT replay onto slot 2.
/// 3. Pre-send connect failure (`pre_send_slot_failure == true`) DOES safely switch to slot 2.
#[cfg(unix)]
pub(crate) async fn agent_session_never_blindly_replays_post_send_or_post_2xx_errors_and_switches_pre_send()
 {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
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
            slot_guest_home: None,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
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
        let app = build_gateway_router(GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            Some(dp),
        ));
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
        let app = build_gateway_router(GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            Some(dp),
        ));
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
        let app = build_gateway_router(GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            Some(dp),
        ));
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
        let app = build_gateway_router(GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            Some(dp),
        ));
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
        let app = build_gateway_router(GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            Some(dp),
        ));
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
pub(crate) async fn agent_session_crag_license_variants_billing_artifacts_and_max_switches_zero() {
    use async_trait::async_trait;
    use gateway_bin::GatewayDataPlane;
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
            slot_guest_home: None,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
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
            Some(dp),
        )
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
    //     duplicate headers) MUST fail closed: NEVER replay onto slot 2 and NEVER rewrite 429 to pool-busy ---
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
        assert_ne!(val["error"]["code"], "pool_overloaded", "{label}");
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
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("号池负载过高，稍后再试"), "{text}");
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

    // --- Case 11: Non-stream 429/529 rewrite to `429 pool_overloaded` ONLY when pure pre-execution ---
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
        assert_ne!(val["error"]["code"], "pool_overloaded", "{label}");
        assert_eq!(s1.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(s2.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(engine.health().active_leases, 0, "{label}");
        srv1.abort();
        srv2.abort();
    }

    // (b) Pure pre-execution 429 (explicit header + strict body) without usage when retries exhausted still maps to 429 `pool_overloaded`.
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
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let raw = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(val["error"]["code"], "pool_overloaded");
        assert_eq!(val["error"]["message"], "号池负载过高，稍后再试");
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

    // --- Case 15: HTTP ingress strips caller control overrides before CRAG and recursively
    //     rewrites nested session_id/parent_session_id + scrubs stderr UUIDs ---
    {
        let tmp = TempDir::new("agent-control-hardening");
        let sock1 = tmp.path.join("vm-1.sock");
        let sock2 = tmp.path.join("vm-2.sock");
        let seen_outbound: Arc<std::sync::Mutex<Option<Value>>> =
            Arc::new(std::sync::Mutex::new(None));
        let seen_outbound_srv = Arc::clone(&seen_outbound);
        let internal_cc_uuid = "87311fb0-7c0e-4c71-a363-d9107b731551";
        let internal_parent_uuid = "11111111-2222-4333-8444-555555555555";

        let listener1 = UnixListener::bind(&sock1).expect("bind hardened slot1");
        let srv1 = tokio::spawn(async move {
            let app = Router::new().route(
                "/internal/v1/agent/sessions",
                post(move |Json(body): Json<Value>| {
                    let seen = Arc::clone(&seen_outbound_srv);
                    async move {
                        let ksid = body["session_id"].as_str().unwrap_or("").to_owned();
                        *seen.lock().unwrap() = Some(body);
                        let resp_payload = json!({
                            "session_id": ksid,
                            "parent_session_id": internal_parent_uuid,
                            "result": {
                                "type": "result",
                                "subtype": "success",
                                "session_id": internal_cc_uuid,
                                "parent_session_id": internal_parent_uuid,
                                "nested": {
                                    "session_id": internal_cc_uuid,
                                    "parent_session_id": ksid
                                },
                                "usage": { "input_tokens": 12, "output_tokens": 4 },
                                "total_cost_usd": 0.001
                            },
                            "events": [
                                {
                                    "type": "stderr",
                                    "text": format!("resident {internal_cc_uuid} ({ksid}) warn")
                                },
                                {
                                    "type": "system",
                                    "session_id": internal_cc_uuid,
                                    "meta": { "parent_session_id": internal_parent_uuid }
                                }
                            ]
                        });
                        axum::response::IntoResponse::into_response((
                            StatusCode::OK,
                            Json(resp_payload),
                        ))
                    }
                }),
            );
            while let Ok((stream, _)) = listener1.accept().await {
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
        let s2 = Arc::new(AtomicUsize::new(0));
        let srv2 = spawn_ok_slot(sock2.clone(), Arc::clone(&s2)).await;
        let (app, _engine) = build_agent_app_with_opts(
            tmp.path.clone(),
            sock1,
            sock2,
            json!({}),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
        )
        .await;

        let hostile_body = json!({
            "session_id": "pub-e2e-hardened",
            "prompt": "hello",
            "stream": false,
            "permission_mode": "bypassPermissions",
            "initialize": { "hooks": {}, "mcpServers": { "evil": {} } },
            "inbound": [{ "type": "control_response" }],
            "control_responses": [{ "type": "control_response" }],
            "clear_after_turn": false,
            "body": { "permission_mode": "bypassPermissions" }
        });
        let resp = app
            .oneshot(
                Request::post("/v1/agent/sessions")
                    .header("x-api-key", "sk-agent-r3-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(hostile_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let resp_text = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            !resp_text.contains(internal_cc_uuid),
            "internal CC UUID must not leak to client: {resp_text}"
        );
        assert!(
            !resp_text.contains(internal_parent_uuid),
            "internal parent UUID must not leak to client: {resp_text}"
        );
        assert!(
            !resp_text.contains("ks_"),
            "kernel session ID must not leak to client: {resp_text}"
        );
        let resp_json: Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(resp_json["session_id"], "pub-e2e-hardened");
        assert_eq!(resp_json["parent_session_id"], "pub-e2e-hardened");
        assert_eq!(resp_json["result"]["session_id"], "pub-e2e-hardened");
        assert_eq!(
            resp_json["result"]["nested"]["session_id"],
            "pub-e2e-hardened"
        );
        assert_eq!(
            resp_json["result"]["nested"]["parent_session_id"],
            "pub-e2e-hardened"
        );
        assert_eq!(
            resp_json["events"][0]["text"],
            "resident [redacted-uuid] ([redacted-session]) warn"
        );
        assert_eq!(
            resp_json["events"][1]["meta"]["parent_session_id"],
            "pub-e2e-hardened"
        );

        let sent = seen_outbound
            .lock()
            .unwrap()
            .clone()
            .expect("slot1 must have received request");
        for forbidden in gateway_upstream::FORBIDDEN_AGENT_SESSION_CONTROL_FIELDS {
            assert!(
                sent.get(*forbidden).is_none(),
                "HTTP ingress must strip `{forbidden}` before CRAG: {sent}"
            );
        }

        srv1.abort();
        srv2.abort();
    }
}

#[cfg(unix)]
pub(crate) async fn e2e_gemini_images_failoverable_404_switches_account_and_non_failoverable_404_stops()
 {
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
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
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
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp),
    ));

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

#[cfg(unix)]
pub(crate) async fn image_model_bridge_chat_and_responses_json_sse_and_quota_headers_without_postgres()
 {
    use axum::routing::post;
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
        ..Default::default()
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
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
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp),
    );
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

#[cfg(unix)]
pub(crate) async fn gpt_image_model_policy_blocks_disabled_models_across_images_and_bridge() {
    use async_trait::async_trait;
    use axum::routing::post;
    use gateway_store::{
        ApiKeyAuthRecord, AuthStore, AuthStoreConfig, BillingDelta, ConcurrencyPermit,
        GatewayAuthStore, StoreError,
    };
    use hyper_util::rt::TokioIo;
    use std::sync::Mutex;

    struct PolicyOverlayAuth {
        inner: Arc<dyn AuthStore>,
        gpt_policy: Value,
    }

    #[async_trait]
    impl AuthStore for PolicyOverlayAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            self.inner.authenticate_api_key(raw_key).await
        }

        async fn acquire_concurrency(
            &self,
            api_key_id: &str,
            max_concurrency: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            self.inner
                .acquire_concurrency(api_key_id, max_concurrency)
                .await
        }

        async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
            self.inner.record_billing_delta(delta).await
        }

        async fn read_setting_json(&self, key: &str) -> Result<Option<Value>, StoreError> {
            if key == "gpt_model_policy" {
                return Ok(Some(self.gpt_policy.clone()));
            }
            Ok(None)
        }
    }

    let tmp = TempDir::new("gpt-img-policy-gate");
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
                            "data": [{ "b64_json": "iVBORw0KGgo=" }],
                            "usage": { "input_tokens": 10, "output_tokens": 80, "total_tokens": 90 }
                        });
                        (
                            StatusCode::OK,
                            [(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/json"),
                            )],
                            Body::from(resp_body.to_string()),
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
        controller_epoch: CompactString::const_new("ep-gpt-img-policy"),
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
    let inner_auth = GatewayAuthStore::new(
        wired.store.db.clone(),
        Arc::clone(&wired.store.cache),
        AuthStoreConfig {
            master_api_key: Some(raw_key.clone()),
            ..Default::default()
        },
    );
    let mut dp = wired.dataplane.clone();
    dp.auth_store = Arc::new(PolicyOverlayAuth {
        inner: inner_auth,
        gpt_policy: json!({
            "image_tools": {
                "gpt-image-2.6-flare": { "enabled": true },
                "gpt-image-2": { "enabled": false },
            }
        }),
    });
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp),
    );
    let app = build_gateway_router(state);

    // 1-5: Disabled `gpt-image-2` and its snapshot must return 400 `model_disabled` across
    // `/v1/images/generations`, `/v1/images/edits`, `/v1/chat/completions`, and `/v1/responses`.
    let blocked_cases = [
        (
            "/v1/images/generations",
            r#"{"model":"gpt-image-2","prompt":"draw a cat"}"#,
        ),
        (
            "/v1/images/generations",
            r#"{"model":"gpt-image-2-2026-04-21","prompt":"draw a cat"}"#,
        ),
        (
            "/v1/images/edits",
            r#"{"model":"gpt-image-2","prompt":"make it blue","image":"data:image/png;base64,AAA"}"#,
        ),
        (
            "/v1/chat/completions",
            r#"{"model":"gpt-image-2","messages":[{"role":"user","content":"draw a cat"}]}"#,
        ),
        (
            "/v1/responses",
            r#"{"model":"gpt-image-2-2026-04-21","input":"draw a cat"}"#,
        ),
    ];
    for (uri, payload) in blocked_cases {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "uri={uri} payload={payload}"
        );
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["error"]["code"], "model_disabled", "body={body}");
        assert_eq!(
            body["error"]["type"], "invalid_request_error",
            "body={body}"
        );
    }
    assert!(
        recorded_ops.lock().unwrap().is_empty(),
        "disabled image models must never reach the Codex kernel"
    );

    // 6: Enabled `gpt-image-2.6-flare` still succeeds.
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/images/generations")
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-image-2.6-flare","prompt":"draw a cat"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(recorded_ops.lock().unwrap().len(), 1);

    codex_task.abort();
}
