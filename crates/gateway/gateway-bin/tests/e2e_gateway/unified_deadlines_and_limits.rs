use super::fixtures::TempDir;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::stream;
use gateway_bin::{GatewayHttpState, GatewayRole, HandoverCoordinator, build_gateway_router};
use gateway_store::{AuthStore, FleetSnapshotStore, LogSink};
use http_body_util::BodyExt;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tower::ServiceExt;

pub(crate) async fn unified_messages_pre_commit_deadline_bounds_slow_ingress_and_shares_budget() {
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
        billing_calls: AtomicUsize,
        auth_delay_ms: AtomicU64,
        conc_delay_ms: AtomicU64,
        rpm_limit: AtomicU32,
        ingress_cap: AtomicU32,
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
                    owner_id: Some("upload-owner".into()),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    rpm: self.rpm_limit.load(Ordering::SeqCst),
                    max_concurrency: Some(4),
                    allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }

        async fn admit_ingress(
            &self,
            key: &ApiKeyAuthRecord,
            now_ms: u64,
            _request_id: &str,
        ) -> Result<(gateway_store::RpmCheckResult, Option<ConcurrencyPermit>), StoreError>
        {
            self.ingress_cap
                .store(key.max_concurrency.unwrap_or(0), Ordering::SeqCst);
            let rpm = self
                .check_and_incr_rpm(&key.id, key.effective_rpm(), now_ms)
                .await?;
            Ok((rpm, None))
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
            self.billing_calls.fetch_add(1, Ordering::SeqCst);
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
    struct UploadSink(std::sync::Mutex<Vec<UsageLogRow>>);
    #[async_trait]
    impl LogSink for UploadSink {
        fn enqueue_usage(&self, row: UsageLogRow) {
            self.0.lock().unwrap().push(row);
        }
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
                },
                "concurrency": { "small_pool_key_cap": true }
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
        billing_calls: AtomicUsize::new(0),
        auth_delay_ms: AtomicU64::new(0),
        conc_delay_ms: AtomicU64::new(0),
        rpm_limit: AtomicU32::new(0),
        ingress_cap: AtomicU32::new(0),
        rollback_rpm_calls: Arc::clone(&rollback_rpm_calls),
    });
    let auth_store: Arc<dyn AuthStore> = auth_concrete.clone();
    let uploads = Arc::new(UploadSink::default());
    let log_sink: Arc<dyn LogSink> = uploads.clone();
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
        GatewayHttpState::new(Arc::clone(&handover), Some(dp)).with_max_body_bytes(16 * 1024),
    );

    let msg_body = || {
        Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#,
        )
    };

    // Subcase A: No body progress within 150ms returns 504 with zero upstream dispatches.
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

    // Subcase A2 (#4711): a body that stalls after a partial upload leaves a structured warn log
    // with the stage and the wire bytes read so far, not a silent 504.
    #[derive(Clone, Default)]
    struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }
    let logs = LogBuf::default();
    // With only one registered dispatch, tracing caches the first emitting thread's
    // interest. A parallel timeout without our thread-local subscriber can disable
    // this shared warn! callsite. Keep both interests registered during capture.
    let _other_threads = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let log_guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish(),
    );
    let partial_body = Body::from_stream(stream::unfold(0u8, |step| async move {
        match step {
            0 => Some((Ok::<Bytes, Infallible>(Bytes::from(vec![b' '; 1024])), 1)),
            _ => {
                tokio::time::sleep(Duration::from_millis(450)).await;
                None
            }
        }
    }));
    let resp_partial = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-ingress-dl")
                .header("anthropic-version", "2023-06-01")
                .header("x-request-id", "req-4711-slow-body")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, "4096")
                .body(partial_body)
                .unwrap(),
        )
        .await
        .unwrap();
    drop(log_guard);
    assert_eq!(resp_partial.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(resp_partial.headers()["x-request-id"], "req-4711-slow-body");
    let ingress = resp_partial.headers()["x-kin-ingress-id"].to_str().unwrap();
    assert_ne!(ingress, "req-4711-slow-body");
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let line = logged
        .lines()
        .find(|l| l.contains(ingress))
        .unwrap_or_else(|| panic!("no pre-commit failure log for slow body: {logged}"));
    for field in [
        "stage=reading_body",
        "bytes_read=1024",
        "content_length=4096",
        "path=/v1/messages",
        "error_code=gateway_timeout",
        "elapsed_ms=",
    ] {
        assert!(line.contains(field), "missing `{field}` in: {line}");
    }
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(auth_concrete.billing_calls.load(Ordering::SeqCst), 0);
    assert_eq!(auth_concrete.ingress_cap.load(Ordering::SeqCst), 0);
    {
        let rows = uploads.0.lock().unwrap();
        assert_eq!(rows.len(), 2, "one usage row per stalled upload");
        let row = &rows[1];
        assert_eq!(row.request_id, ingress);
        assert_eq!(row.path.as_deref(), Some("/v1/messages"));
        assert_eq!(row.api_key_id.as_deref(), Some("ak_unified_dl"));
        assert_eq!(row.user_id.as_deref(), Some("upload-owner"));
        assert_eq!(row.status, Some(504));
        assert_eq!(row.error_code.as_deref(), Some("gateway_timeout"));
        assert_eq!(row.attempt_count, Some(0));
        assert_eq!(row.upstream_status, None);
        assert_eq!((row.input_tokens, row.output_tokens), (0, 0));
        assert_eq!((row.actual_cost, row.total_cost), (Some(0.0), Some(0.0)));
        let details: serde_json::Value =
            serde_json::from_str(row.error_details.as_deref().unwrap()).unwrap();
        assert_eq!(details["stage"], "reading_body");
        assert_eq!(details["bytes_read"], 1024);
        assert_eq!(details["content_length"], 4096);
    }

    // Wire and decoded limits apply before admission. Never attribute an invalid key or log opt-out.
    for (key, mode, compressed) in [
        ("invalid", "normal", false),
        ("sk-unified-ingress-dl", "off", false),
        ("sk-unified-ingress-dl", "normal", false),
        ("sk-unified-ingress-dl", "normal", true),
    ] {
        let mut request = Request::post("/v1/responses")
            .header("x-api-key", key)
            .header("x-kin-log", mode);
        let bytes = vec![b' '; 16 * 1024 + 1];
        let body = if compressed {
            request = request.header(header::CONTENT_ENCODING, "zstd");
            Body::from(zstd::stream::encode_all(bytes.as_slice(), 1).unwrap())
        } else {
            Body::from(bytes)
        };
        let resp = app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
    {
        let rows = uploads.0.lock().unwrap();
        assert_eq!(rows.len(), 4);
        for row in &rows[2..] {
            assert_eq!(row.status, Some(413));
            assert_eq!(row.error_code.as_deref(), Some("payload_too_large"));
            assert_eq!(row.attempt_count, Some(0));
            assert_eq!(row.actual_cost, Some(0.0));
        }
    }
    assert_eq!(auth_concrete.billing_calls.load(Ordering::SeqCst), 0);
    assert_eq!(auth_concrete.ingress_cap.load(Ordering::SeqCst), 0);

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
    // A lost Redis reply can retain the original permit without a second acquisition.
    // The one-account watermark must already apply to the combined admission.
    assert_eq!(auth_concrete.ingress_cap.load(Ordering::SeqCst), 3);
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

    // #4711: chunked upload longer than the entire pre-commit budget, followed by an 80ms upstream.
    let progressing = Body::from_stream(stream::unfold(0, move |step| async move {
        match step {
            0..=4 => {
                tokio::time::sleep(Duration::from_millis(45)).await;
                Some((Ok::<_, Infallible>(Bytes::from(vec![b' '; 2048])), step + 1))
            }
            5 => Some((Ok(msg_body()), 6)),
            _ => None,
        }
    }));
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("x-api-key", "sk-unified-ingress-dl")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(progressing)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), hits_before_ok + 2);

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

pub(crate) async fn unified_native_anthropic_nonstream_stalled_billing_stages_overlay_and_respects_deadline()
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

    #[derive(Clone)]
    struct StalledNativeBillingAuth {
        keys: Arc<Mutex<HashMap<String, ApiKeyAuthRecord>>>,
        overlay_req_used: Arc<Mutex<HashMap<String, i64>>>,
        persisted_req_used: Arc<Mutex<HashMap<String, i64>>>,
        active_conc: Arc<AtomicUsize>,
        billing_done: Arc<AtomicUsize>,
        billing_entered_count: Arc<AtomicUsize>,
        billing_entered: Arc<tokio::sync::Notify>,
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl AuthStore for StalledNativeBillingAuth {
        async fn reserve_request_quota(
            &self,
            key_id: &str,
            _request_id: &str,
        ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
            assert_eq!(key_id, "ak_unified_capped");
            Ok(Some(Arc::new(self.clone())))
        }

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
        keys: Arc::new(Mutex::new(keys)),
        overlay_req_used: Arc::new(Mutex::new(HashMap::new())),
        persisted_req_used: Arc::new(Mutex::new(HashMap::new())),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
    let app = build_gateway_router(GatewayHttpState::new(Arc::clone(&handover), Some(dp)));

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

pub(crate) async fn unified_unauth_and_non_master_pin_header_capped_at_55s_while_master_gets_configured_deadline()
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
        revocable_lookups: AtomicUsize,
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
                "sk-revoked" if self.revocable_lookups.fetch_add(1, Ordering::SeqCst) > 0 => {
                    Ok(None)
                }
                "sk-non-master-pin" | "sk-revoked" => Ok(Some(ApiKeyAuthRecord {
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
        revocable_lookups: AtomicUsize::new(0),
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
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp),
    ));

    let msg_bytes = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":32,"messages":[{"role":"user","content":"pin"}]}"#,
    );

    // #4711: 2 MiB at ~26 KiB/s should reach JSON validation, even with the normal 55s cap.
    let upload = |chunks, size| {
        Body::from_stream(stream::unfold(chunks, move |left| async move {
            if left == 0 {
                return None;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            Some((Ok::<_, Infallible>(Bytes::from(vec![b' '; size])), left - 1))
        }))
    };
    let started = tokio::time::Instant::now();
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/responses")
                .header(header::AUTHORIZATION, "Bearer sk-non-master-pin")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, 2 * 1024 * 1024)
                .body(upload(8, 256 * 1024))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(started.elapsed() >= Duration::from_secs(80));

    // Long uploads must re-check authority. An unverified request gets no extension at all.
    for (key, expected) in [
        ("sk-revoked", StatusCode::UNAUTHORIZED),
        ("invalid", StatusCode::GATEWAY_TIMEOUT),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/responses")
                    .header("x-api-key", key)
                    .body(upload(8, 256 * 1024))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected);
    }

    // Neither empty frames nor a trickle can buy arbitrary time. Even sustained input is bounded.
    for (size, cap) in [(0, 55), (1, 55), (256 * 1024, 600)] {
        let started = tokio::time::Instant::now();
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/responses")
                    .header(header::AUTHORIZATION, "Bearer sk-non-master-pin")
                    .header(header::CONTENT_LENGTH, 20 * 1024 * 1024)
                    .body(upload(70, size))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(started.elapsed().as_secs(), cap, "chunk size {size}");
    }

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

pub(crate) async fn unified_auth_rpm_timeout_rolls_back_late_commit_and_holds_handover_drain() {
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
    let app = build_gateway_router(GatewayHttpState::new(Arc::clone(&handover), Some(dp)));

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

pub(crate) async fn unified_auth_rpm_handler_drop_rolls_back_late_commit_and_holds_handover_drain()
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
    let app = build_gateway_router(GatewayHttpState::new(Arc::clone(&handover), Some(dp)));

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

pub(crate) async fn unified_conc_timeout_mid_user_slot_does_not_leak_key_concurrency_slot() {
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp),
    ));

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
