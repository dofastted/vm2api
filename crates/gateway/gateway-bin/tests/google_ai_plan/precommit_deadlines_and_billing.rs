use super::fixtures::{
    AllowAllLicense, FileBackedTestFleet, TestAuthStore, TestLogSink, bootstrap_gemini_engine,
    temp_test_dir,
};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_bin::{
    DataplaneMode, DataplanePlatforms, GatewayDataPlane, GatewayHttpState, GatewayRole,
    GatewayRuntimeMeta, HandoverCoordinator, build_gateway_router,
};
use gateway_risk::NoopPreDispatchGate;
use gateway_store::{ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, StoreError};
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
    FailoverRunner, GoogleAiPlanClient, GoogleAiPlanStore, PriceCatalog,
    StoredGoogleAiPlanCredential, current_time_ms, generate_dpop_key,
};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tower::ServiceExt;

pub(crate) async fn native_gap_interactions_enforces_precommit_deadline_on_non_streaming_drip_without_cutting_committed_stream()
 {
    use futures_util::{StreamExt, stream};
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    let dir = temp_test_dir("gap_native_precommit_deadline");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let non_stream_hits = Arc::new(AtomicUsize::new(0));
    let non_stream_chunks = Arc::new(AtomicUsize::new(0));
    let non_2xx_drip_hits = Arc::new(AtomicUsize::new(0));
    let non_2xx_drip_chunks = Arc::new(AtomicUsize::new(0));
    let stream_hits = Arc::new(AtomicUsize::new(0));
    let ns_hits_srv = Arc::clone(&non_stream_hits);
    let ns_chunks_srv = Arc::clone(&non_stream_chunks);
    let n2_hits_srv = Arc::clone(&non_2xx_drip_hits);
    let n2_chunks_srv = Arc::clone(&non_2xx_drip_chunks);
    let st_hits_srv = Arc::clone(&stream_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mock_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let ns_h = Arc::clone(&ns_hits_srv);
            let ns_c = Arc::clone(&ns_chunks_srv);
            let n2_h = Arc::clone(&n2_hits_srv);
            let n2_c = Arc::clone(&n2_chunks_srv);
            let st_h = Arc::clone(&st_hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let ns_h = Arc::clone(&ns_h);
                    let ns_c = Arc::clone(&ns_c);
                    let n2_h = Arc::clone(&n2_h);
                    let n2_c = Arc::clone(&n2_c);
                    let st_h = Arc::clone(&st_h);
                    async move {
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        let body_s = v.to_string();
                        if body_s.contains("drip-503-test") {
                            n2_h.fetch_add(1, Ordering::SeqCst);
                            let drip_err = stream::unfold((), move |_| {
                                let n2_c = Arc::clone(&n2_c);
                                async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                    n2_c.fetch_add(1, Ordering::SeqCst);
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(b" "))),
                                        (),
                                    ))
                                }
                            });
                            return Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::SERVICE_UNAVAILABLE)
                                    .header("content-type", "application/json")
                                    .body(BodyExt::boxed(StreamBody::new(drip_err)))
                                    .unwrap(),
                            );
                        }
                        if body_s.contains("silent-stream-test") {
                            let silent = stream::once(async {
                                Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                    b"data: {\"event_type\":\"interaction.start\"}\n\n",
                                )))
                            })
                            .chain(stream::pending());
                            return Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(BodyExt::boxed(StreamBody::new(silent)))
                                    .unwrap(),
                            );
                        }
                        let is_stream_test = body_s.contains("committed-stream-test");
                        if !is_stream_test {
                            ns_h.fetch_add(1, Ordering::SeqCst);
                            let drip = stream::unfold((), move |_| {
                                let ns_c = Arc::clone(&ns_c);
                                async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                    ns_c.fetch_add(1, Ordering::SeqCst);
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            b": keepalive\n\n",
                                        ))),
                                        (),
                                    ))
                                }
                            });
                            return Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(BodyExt::boxed(StreamBody::new(drip)))
                                    .unwrap(),
                            );
                        }
                        st_h.fetch_add(1, Ordering::SeqCst);
                        let committed_sse = stream::unfold(0u8, |step| async move {
                            match step {
                                0 => {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            b"data: {\"event_type\":\"interaction.start\"}\n\n",
                                        ))),
                                        1,
                                    ))
                                }
                                1 => {
                                    // Sleep longer than 120ms pre-commit deadline, well within 2000ms idle timeout
                                    tokio::time::sleep(std::time::Duration::from_millis(220)).await;
                                    let done = concat!(
                                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-dl\",\"status\":\"completed\",\"outputs\":[{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"total_input_tokens\":5,\"total_output_tokens\":3}}}\n\n",
                                        "data: [DONE]\n\n"
                                    );
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            done.as_bytes(),
                                        ))),
                                        2,
                                    ))
                                }
                                _ => None,
                            }
                        });
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(BodyExt::boxed(StreamBody::new(committed_sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 120
            },
            "gemini": {
                "official_forward": {
                    "enabled": true,
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "header_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 2000
                }
            }
        }),
    );
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DataplanePlatforms::all().owned_node_types());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gap-dl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:env-dl"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("env-dl"),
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:env-dl"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("env-dl"),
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

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store
        .save_credential(
            "env-dl",
            StoredGoogleAiPlanCredential {
                access_token: "tok-dl".to_owned(),
                refresh_token: "rt-dl".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("dl@ultra.dev".to_owned()),
                sub: Some("sub-dl".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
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
        .with_dataplane_platforms(DataplanePlatforms::all())
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir),
            base_url: Some("https://gw.example.test".to_owned()),
            rewrite_enabled: false,
        }),
    );

    // 1) Non-streaming dripping response MUST stop at 120ms pre-commit deadline with 504 + clean lease release
    let t_ns = std::time::Instant::now();
    let ns_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "drip-non-stream" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ns_resp.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(t_ns.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(non_stream_hits.load(Ordering::SeqCst), 1);
    assert!(
        non_stream_chunks.load(Ordering::SeqCst) >= 2,
        "expected >= 2 dripped chunks before 504, got {}",
        non_stream_chunks.load(Ordering::SeqCst)
    );
    assert_eq!(engine.health().active_leases, 0);

    // 2) Clear node timeout penalty, verify non-2xx dripping error body respects 120ms pre-commit deadline!
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("gemini_env:env-dl"),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });
    let t_n2 = std::time::Instant::now();
    let n2_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "drip-503-test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(n2_resp.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(t_n2.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(non_2xx_drip_hits.load(Ordering::SeqCst), 1);
    assert!(
        non_2xx_drip_chunks.load(Ordering::SeqCst) >= 2,
        "expected >= 2 dripped chunks on non-2xx error body, got {}",
        non_2xx_drip_chunks.load(Ordering::SeqCst)
    );
    assert_eq!(engine.health().active_leases, 0);

    // 3) Clear penalty again, then verify committed streaming (`stream: true`) still runs past 120ms!
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("gemini_env:env-dl"),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: false,
    });
    let st_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "committed-stream-test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_resp.status(), StatusCode::OK);
    let st_bytes = st_resp.into_body().collect().await.unwrap().to_bytes();
    let st_text = String::from_utf8_lossy(&st_bytes);
    assert!(st_text.contains("interaction.completed"), "got: {st_text}");
    assert_eq!(stream_hits.load(Ordering::SeqCst), 1);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(engine.health().active_leases, 0);

    // 4) A client that leaves while the upstream is silent frees the lease at once,
    //    long before the 2 s idle timeout.
    let gone = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "silent-stream-test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gone.status(), StatusCode::OK);
    let mut body = gone.into_body();
    body.frame().await.unwrap().unwrap();
    assert_eq!(engine.health().active_leases, 1);
    drop(body);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(engine.health().active_leases, 0);

    mock_srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

pub(crate) async fn native_gap_non_streaming_slow_billing_respects_deadline_releases_permit_and_finishes_billing()
 {
    use futures_util::stream;
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    #[derive(Clone)]
    struct SlowBillingAuthStore {
        keys: Arc<Mutex<HashMap<String, ApiKeyAuthRecord>>>,
        overlay_req_used: Arc<Mutex<HashMap<String, i64>>>,
        persisted_req_used: Arc<Mutex<HashMap<String, i64>>>,
        reserved: bool,
        active_conc: Arc<AtomicUsize>,
        billing: Arc<Mutex<Vec<BillingDelta>>>,
        billing_done: Arc<AtomicUsize>,
        billing_entered_count: Arc<AtomicUsize>,
        billing_entered: Arc<tokio::sync::Notify>,
        gate_open: Arc<AtomicBool>,
        gate_notify: Arc<tokio::sync::Notify>,
    }

    async fn wait_billing_entered(
        count: &AtomicUsize,
        notify: &tokio::sync::Notify,
        target: usize,
    ) {
        while count.load(Ordering::SeqCst) < target {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if count.load(Ordering::SeqCst) >= target {
                break;
            }
            notified.await;
        }
    }

    impl SlowBillingAuthStore {
        fn build_effective_record(&self, raw_key: &str) -> Option<ApiKeyAuthRecord> {
            let mut rec = self.keys.lock().unwrap().get(raw_key)?.clone();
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
            Some(rec)
        }
    }

    #[async_trait]
    impl AuthStore for SlowBillingAuthStore {
        async fn reserve_request_quota(
            &self,
            key_id: &str,
            request_id: &str,
        ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
            assert_eq!(key_id, "ak_capped_slow");
            assert!(!self.reserved && !request_id.is_empty());
            Ok(Some(Arc::new(Self {
                reserved: true,
                ..self.clone()
            })))
        }

        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok(self.build_effective_record(raw_key))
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
                "slot-1",
                Some(Box::new(move || {
                    active_drop.fetch_sub(1, Ordering::SeqCst);
                })),
            ))
        }
        fn stage_billing_overlay(&self, delta: &BillingDelta) -> bool {
            assert_eq!(self.reserved, delta.api_key_id.as_str() == "ak_capped_slow");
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
            self.billing.lock().unwrap().push(delta);
            self.billing_done.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let dir = temp_test_dir("gap_slow_billing");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_hits_srv = Arc::clone(&upstream_hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mock_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&upstream_hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let body_s = String::from_utf8_lossy(&bytes);
                        assert!(body_s.contains("SYN_PLAN_INJECTED_123"));
                        let sse = if body_s.contains("fast-failed-with-usage") {
                            concat!(
                                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-fail\",\"status\":\"failed\",\"usage\":{\"total_input_tokens\":18,\"total_output_tokens\":4}}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        } else {
                            concat!(
                                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"text\":\"think SYN_PLAN_\"}}}\n\n",
                                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"text\":\"INJECTED_123\"}}}\n\n",
                                "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"text\",\"text\":\"SYN_PLAN_\"}}\n\n",
                                "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"text\",\"text\":\"INJECTED_123 ok\"}}\n\n",
                                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-ok\",\"status\":\"completed\",\"outputs\":[{\"type\":\"text\",\"text\":\"SYN_PLAN_INJECTED_123 ok\"}],\"usage\":{\"total_input_tokens\":40,\"total_cached_tokens\":12,\"total_output_tokens\":10,\"total_tokens\":50}}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        };
                        let s = stream::once(async move {
                            Ok::<_, Infallible>(Frame::data(Bytes::from(sse)))
                        });
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(BodyExt::boxed(StreamBody::new(s)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 350
            },
            "compatibility": {
                "craggemini_persona_preset":"official_full",
                "craggemini_usage_passthrough_presets":{"official_full":true}
            },
            "gemini": {
                "official_forward": {
                    "system_prompt_mode":"append",
                    "system_prompt_text":"SYN_PLAN_INJECTED_123",
                    "enabled": true,
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "header_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 2000
                }
            }
        }),
    );

    let active_conc = Arc::new(AtomicUsize::new(0));
    let billing = Arc::new(Mutex::new(Vec::new()));
    let billing_done = Arc::new(AtomicUsize::new(0));
    let billing_entered_count = Arc::new(AtomicUsize::new(0));
    let billing_entered = Arc::new(tokio::sync::Notify::new());
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate_notify = Arc::new(tokio::sync::Notify::new());
    let mut keys = HashMap::new();
    keys.insert(
        "sk-slow-billing".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_slow_billing"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            max_concurrency: Some(1),
            ..Default::default()
        },
    );
    keys.insert(
        "sk-capped-slow".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_capped_slow"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            max_concurrency: Some(1),
            quota_requests: 1,
            quota_requests_used: 0,
            ..Default::default()
        },
    );
    let auth_store: Arc<dyn AuthStore> = Arc::new(SlowBillingAuthStore {
        keys: Arc::new(Mutex::new(keys)),
        overlay_req_used: Arc::default(),
        persisted_req_used: Arc::default(),
        reserved: false,
        active_conc: Arc::clone(&active_conc),
        billing: Arc::clone(&billing),
        billing_done: Arc::clone(&billing_done),
        billing_entered_count: Arc::clone(&billing_entered_count),
        billing_entered: Arc::clone(&billing_entered),
        gate_open: Arc::clone(&gate_open),
        gate_notify: Arc::clone(&gate_notify),
    });
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-sb"]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store
        .save_credential(
            "env-sb",
            StoredGoogleAiPlanCredential {
                access_token: "tok-sb".to_owned(),
                refresh_token: "rt-sb".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("sb@ultra.dev".to_owned()),
                sub: Some("sub-sb".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth_store),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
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
        .with_dataplane_platforms(DataplanePlatforms::all())
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir),
            base_url: Some("https://gw.example.test".to_owned()),
            rewrite_enabled: false,
        }),
    );

    // Subcase A: Concurrency permit (max_concurrency=1) is released BEFORE bounded billing wait ends,
    // AND InflightGuard keeps graceful shutdown drain blocked until detached billing completes!
    let app1 = app.clone();
    let t1 = std::time::Instant::now();
    let req1_fut = tokio::spawn(async move {
        app1.oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header("x-request-id", "reused-public-id")
                .header("x-kin-ingress-id", "spoofed")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    });
    // Wait until Req 1's detached billing task enters slow `record_billing_delta_with_stage`
    // (Req 1 is STILL waiting inside its 350ms bounded wait and has NOT returned HTTP 200 yet!).
    wait_billing_entered(&billing_entered_count, &billing_entered, 1).await;
    assert!(
        !req1_fut.is_finished(),
        "Req 1 HTTP future must still be pending inside its bounded billing wait"
    );
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Fire Req 2 immediately while Req 1 is still pending in its bounded wait on max_concurrency=1!
    let app2 = app.clone();
    let req2_fut = tokio::spawn(async move {
        app2.oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header("x-request-id", "reused-public-id")
                .header("x-kin-ingress-id", "spoofed")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    });
    wait_billing_entered(&billing_entered_count, &billing_entered, 2).await;
    // Prove Req 2 acquired the max_concurrency=1 permit, completed upstream, and entered billing
    // BEFORE Req 1 finished its bounded billing wait!
    assert!(
        !req1_fut.is_finished(),
        "Req 2 must run and release permit while Req 1 HTTP future is still waiting for bounded billing deadline"
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 2);
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    let resp2 = req2_fut.await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let resp1 = req1_fut.await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    for resp in [&resp1, &resp2] {
        assert_eq!(resp.headers()["x-request-id"], "reused-public-id");
        assert!(!resp.headers().contains_key("x-vm2api-request-id"));
        assert_ne!(resp.headers()["x-kin-ingress-id"], "spoofed");
        assert_ne!(resp.headers()["x-kin-ingress-id"], "reused-public-id");
        assert!(
            log_sink.usage.lock().unwrap().iter().any(|row| {
                row.request_id == resp.headers()["x-kin-ingress-id"].to_str().unwrap()
            })
        );
    }
    assert_ne!(
        resp1.headers()["x-kin-ingress-id"],
        resp2.headers()["x-kin-ingress-id"]
    );
    assert!(t1.elapsed() < std::time::Duration::from_millis(900));
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(log_sink.usage.lock().unwrap().len(), 2);
    let body = resp1.into_body().collect().await.unwrap().to_bytes();
    let answer: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["usage"]["total_input_tokens"], 35);
    assert_eq!(answer["usage"]["total_cached_tokens"], 7);
    assert_eq!(answer["usage"]["total_tokens"], 45);
    assert!(!answer.to_string().contains("SYN_PLAN_"));

    // Both detached billing tasks are still blocked and tracked by HandoverCoordinator::wait_inflight_drain!
    assert_eq!(handover.in_flight_count(), 2);
    {
        let mut drain_fut =
            Box::pin(handover.wait_inflight_drain(std::time::Duration::from_secs(2)));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(60), &mut drain_fut)
                .await
                .is_err(),
            "shutdown drain must wait while detached GAP billing tasks remain in flight"
        );
        gate_open.store(true, Ordering::SeqCst);
        gate_notify.notify_waiters();
        assert!(drain_fut.await);
    }
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 2);

    // Subcase B: Quota cap visibility under slow sync flush (`quota_requests=1`, `max_concurrency=1`):
    // Next serial request MUST be rejected with 429 BEFORE touching upstream while Req 1 flush is still blocked!
    gate_open.store(false, Ordering::SeqCst);
    let hits_before_cap = upstream_hits.load(Ordering::SeqCst);
    let cap_resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-capped-slow")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_resp1.status(), StatusCode::OK);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), hits_before_cap + 1);
    assert_eq!(handover.in_flight_count(), 1);

    // Slow DB flush is STILL blocked, yet sequential Request 2 MUST immediately see quota exhausted (429) and skip upstream!
    let cap_resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-capped-slow")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_resp2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), hits_before_cap + 1);
    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(
        handover
            .wait_inflight_drain(std::time::Duration::from_secs(2))
            .await
    );
    assert_eq!(billing_done.load(Ordering::SeqCst), 3);

    // Subcase C: Streaming SSE reaches EOF & frees concurrency permit BEFORE slow billing finishes,
    // while keeping InflightGuard alive until billing finishes!
    gate_open.store(false, Ordering::SeqCst);
    let t_stream = std::time::Instant::now();
    let stream_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header("x-request-id", "stream-public-id")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-ok" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    assert_eq!(stream_resp.headers()["x-request-id"], "stream-public-id");
    assert_eq!(
        stream_resp.headers()["x-vm2api-request-id"],
        "stream-public-id"
    );
    assert_ne!(
        stream_resp.headers()["x-kin-ingress-id"],
        "stream-public-id"
    );
    let stream_bytes = stream_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        t_stream.elapsed() < std::time::Duration::from_millis(300),
        "slow billing delayed streaming SSE EOF: {:?}",
        t_stream.elapsed()
    );
    let visible = String::from_utf8_lossy(&stream_bytes);
    assert!(visible.contains("interaction.completed") && visible.contains("think"));
    assert!(
        visible.contains("\"total_input_tokens\":35")
            && visible.contains("\"total_cached_tokens\":7")
    );
    assert!(!visible.contains("SYN_PLAN_") && !visible.contains("INJECTED_123"));
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(handover.in_flight_count(), 1);
    gate_open.store(true, Ordering::SeqCst);
    gate_notify.notify_waiters();
    assert!(
        handover
            .wait_inflight_drain(std::time::Duration::from_secs(2))
            .await
    );
    assert_eq!(billing_done.load(Ordering::SeqCst), 4);

    // Subcase D: Non-streaming error arm with non-zero usage also respects deadline, frees permit, and finishes billing!
    gate_open.store(false, Ordering::SeqCst);
    let t3 = std::time::Instant::now();
    let resp3 = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-slow-billing")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "fast-failed-with-usage" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::BAD_GATEWAY);
    assert!(t3.elapsed() < std::time::Duration::from_millis(700));
    assert_eq!(active_conc.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(handover.in_flight_count(), 1);
    assert_eq!(billing_done.load(Ordering::SeqCst), 4);
    {
        let mut drain_fut =
            Box::pin(handover.wait_inflight_drain(std::time::Duration::from_secs(2)));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(60), &mut drain_fut)
                .await
                .is_err(),
            "shutdown drain must wait while detached error-arm GAP billing task remains in flight"
        );
        gate_open.store(true, Ordering::SeqCst);
        gate_notify.notify_waiters();
        assert!(drain_fut.await);
    }
    assert_eq!(handover.in_flight_count(), 0);
    assert_eq!(billing_done.load(Ordering::SeqCst), 5);

    let recorded = billing.lock().unwrap();
    assert_eq!(recorded.len(), 5);
    assert_eq!(
        recorded
            .iter()
            .filter(|d| d.tokens_in == 28 && d.cache_read == 7 && d.tokens_out == 10)
            .count(),
        4
    );
    assert!(
        recorded
            .iter()
            .any(|d| d.tokens_in == 13 && d.tokens_out == 4)
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|d| d.api_key_id.as_str() == "ak_capped_slow")
            .count(),
        1
    );

    mock_srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

pub(crate) async fn native_gap_pre_commit_deadline_bounds_slow_auth_and_slow_concurrency_permit() {
    use futures_util::stream;
    use http_body_util::{StreamBody, combinators::BoxBody};
    use hyper::body::Frame;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::TcpListener;

    struct ConfigurableSlowPreCommitAuth {
        auth_delay_ms: AtomicU64,
        conc_delay_ms: AtomicU64,
    }

    #[async_trait]
    impl AuthStore for ConfigurableSlowPreCommitAuth {
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            let ms = self.auth_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            if raw_key == "sk-gap-deadline" {
                Ok(Some(ApiKeyAuthRecord {
                    id: CompactString::const_new("ak_gap_deadline"),
                    role: CompactString::const_new("user"),
                    status: CompactString::const_new("active"),
                    max_concurrency: Some(1),
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }

        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            let ms = self.conc_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            Ok(ConcurrencyPermit::new(key_id, "slot-1", None))
        }

        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    let dir = temp_test_dir("gap_precommit_deadline");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_hits_srv = Arc::clone(&upstream_hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mock_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&upstream_hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let sse = concat!(
                            "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-ok\",\"status\":\"completed\",\"outputs\":[{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":5}}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        let s = stream::once(async move {
                            Ok::<_, Infallible>(Frame::data(Bytes::from(sse)))
                        });
                        let body: BoxBody<Bytes, Infallible> = BodyExt::boxed(StreamBody::new(s));
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(body)
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
            "failover": {
                "max_account_switches": 0,
                "total_retry_deadline_ms": 120
            },
            "gemini": {
                "official_forward": {
                    "enabled": true,
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "header_timeout_ms": 5000,
                    "stream_idle_timeout_ms": 2000
                }
            }
        }),
    );

    let auth_concrete = Arc::new(ConfigurableSlowPreCommitAuth {
        auth_delay_ms: AtomicU64::new(0),
        conc_delay_ms: AtomicU64::new(0),
    });
    let auth_store: Arc<dyn AuthStore> = auth_concrete.clone();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-pd"]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store
        .save_credential(
            "env-pd",
            StoredGoogleAiPlanCredential {
                access_token: "tok-pd".to_owned(),
                refresh_token: "rt-pd".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("pd@ultra.dev".to_owned()),
                sub: Some("sub-pd".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::clone(&auth_store),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(handover, DataplaneMode::Anthropic, "127.0.0.1:1", Some(dp))
            .with_dataplane_platforms(DataplanePlatforms::all())
            .with_runtime_meta(GatewayRuntimeMeta {
                project_root: Some(dir.clone()),
                data_dir: Some(data_dir),
                base_url: Some("https://gw.example.test".to_owned()),
                rewrite_enabled: false,
            }),
    );

    let send_req = || {
        Request::builder()
            .method(Method::POST)
            .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
            .header("authorization", "Bearer sk-gap-deadline")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "model": "gemini-4-hydrogen",
                    "stream": false,
                    "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "hello" }] }]
                })
                .to_string(),
            ))
            .unwrap()
    };

    // Subcase A: Slow auth lookup (> total_retry_deadline_ms) must return 504 with zero upstream dispatches.
    auth_concrete.auth_delay_ms.store(400, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(0, Ordering::SeqCst);
    let t_auth = std::time::Instant::now();
    let resp_auth = app.clone().oneshot(send_req()).await.unwrap();
    assert_eq!(resp_auth.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_auth.elapsed() < std::time::Duration::from_millis(300),
        "slow auth exceeded pre-commit deadline: {:?}",
        t_auth.elapsed()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Subcase B: Slow concurrency permit acquisition (> total_retry_deadline_ms) must return 504 with zero upstream dispatches.
    auth_concrete.auth_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(400, Ordering::SeqCst);
    let t_conc = std::time::Instant::now();
    let resp_conc = app.clone().oneshot(send_req()).await.unwrap();
    assert_eq!(resp_conc.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        t_conc.elapsed() < std::time::Duration::from_millis(300),
        "slow conc exceeded pre-commit deadline: {:?}",
        t_conc.elapsed()
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
    assert_eq!(engine.health().active_leases, 0);

    // Subcase C: Normal fast control dispatches once cleanly.
    auth_concrete.auth_delay_ms.store(0, Ordering::SeqCst);
    auth_concrete.conc_delay_ms.store(0, Ordering::SeqCst);
    let resp_ok = app.oneshot(send_req()).await.unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);
    assert_eq!(engine.health().active_leases, 0);

    mock_srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
