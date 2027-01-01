use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum PlanReply {
    ConnectRefused,
    Rejected,
    ErrorFrame,
    NoHeaders,
    Truncated,
}

#[tokio::test]
async fn google_plan_header_timeout_stops_fallback() {
    check_plan_failover(PlanReply::NoHeaders, false, "auto_fallback").await;
}

#[tokio::test]
async fn google_plan_header_timeout_stops_account_switch() {
    check_plan_failover(PlanReply::NoHeaders, true, "google_ai_plan").await;
}

#[tokio::test]
async fn google_plan_truncated_stream_stops_fallback() {
    check_plan_failover(PlanReply::Truncated, true, "auto_fallback").await;
}

#[tokio::test]
async fn google_plan_truncated_nonstream_stops_fallback() {
    check_plan_failover(PlanReply::Truncated, false, "auto_fallback").await;
}

#[tokio::test]
async fn google_plan_connect_failure_and_rejection_allow_fallback() {
    for reply in [
        PlanReply::ConnectRefused,
        PlanReply::Rejected,
        PlanReply::ErrorFrame,
    ] {
        check_plan_failover(reply, false, "auto_fallback").await;
    }
    check_plan_failover(PlanReply::Rejected, false, "google_ai_plan").await;
}

async fn check_plan_failover(reply: PlanReply, stream: bool, mode: &str) {
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let plan_addr = if reply == PlanReply::ConnectRefused {
        TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
    } else {
        addr
    };
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = hits.clone();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let seen = seen.clone();
            let service = service_fn(move |req: Request<Incoming>| {
                let seen = seen.clone();
                async move {
                    let path = req.uri().path().to_owned();
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let (status, data) = if path.ends_with("/interactions:createPerUserQuota") {
                        assert!(!body.is_empty());
                        seen.lock().unwrap().push("plan");
                        match reply {
                            PlanReply::NoHeaders => std::future::pending().await,
                            PlanReply::Truncated => (200, ": opening\n\n"),
                            PlanReply::Rejected => {
                                (503, r#"{"error":{"code":503,"status":"UNAVAILABLE"}}"#)
                            }
                            PlanReply::ErrorFrame => (
                                200,
                                "data: {\"event_type\":\"error\",\"error\":{\"code\":\"unavailable\",\"message\":\"Unavailable\"}}\n\n",
                            ),
                            PlanReply::ConnectRefused => unreachable!(),
                        }
                    } else if path == "/internal/health" {
                        (200, "{}")
                    } else {
                        seen.lock().unwrap().push("crag");
                        (
                            200,
                            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"RECOVERED\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                        )
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .header("content-type", "text/event-stream")
                            .body(http_body_util::Full::new(Bytes::from_static(
                                data.as_bytes(),
                            )))
                            .unwrap(),
                    )
                }
            });
            tokio::spawn(
                hyper_http1::Builder::new().serve_connection(TokioIo::new(socket), service),
            );
        }
    });

    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
    let now = crate::google_ai_plan::current_time_ms();
    store
        .save_credential(
            "gem-a",
            StoredGoogleAiPlanCredential {
                access_token: "fixture".into(),
                refresh_token: "fixture".into(),
                expires_at_ms: now + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec![],
                email: None,
                sub: None,
                reauth_required: false,
                last_error: None,
                updated_at_ms: now,
            },
        )
        .await
        .unwrap();
    let mut fleet = MockFleetStore {
        routing_raw: json!({
            "gemini": {"official_forward": {"enabled":true, "base_url":format!("http://{plan_addr}/v1beta"), "default_transport": mode}},
            "failover": {"first_byte_timeout_ms":400,"total_retry_deadline_ms":10_000}
        }),
        ..Default::default()
    };
    let mut pool = PoolConfig {
        id: "__virtual_gemini__".into(),
        ..Default::default()
    };
    let mut nodes = vec![];
    for (id, tier) in [("gem-a", 10), ("gem-b", 5)] {
        let key = CompactString::from(format!("gemini_env:{id}"));
        nodes.push(
            serde_json::from_value(json!({
                "node_key":key, "node_id":id, "node_type":NodeType::GeminiEnv,
                "provider":Provider::Google, "weight_tier":tier, "capacity":{"max_concurrency":4}
            }))
            .unwrap(),
        );
        pool.members.push(PoolMemberConfig {
            node_key: key.clone(),
            node_type: NodeType::GeminiEnv,
            node_id: id.into(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: Some(tier),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        });
        fleet.vms.insert(
            id.into(),
            Arc::new(VmRuntimeRecord {
                vm_id: id.into(),
                node_key: key,
                account_id: Some(id.into()),
                dataplane: "http_mock".into(),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..Default::default()
            }),
        );
    }
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "plan-test".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes,
            pools: vec![pool],
            ..Default::default()
        },
        ..Default::default()
    });
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        engine.clone(),
        Arc::new(MockAuthStore::default()),
        fleet.clone(),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            dir.clone(),
            fleet.clone(),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    )
    .with_google_ai_plan_client(GoogleAiPlanClient::new(store, fleet));
    let outcome = runner
        .execute_unified(UnifiedRequestContext {
            request_id: "plan-test".into(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".into(),
            path: "/v1/messages".into(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(
                    &json!({"model":"gemini-4-neon","max_tokens":64,"stream":stream,
            "messages":[{"role":"user","content":"hello"}]}),
                )
                .unwrap(),
            ),
            api_key: ApiKeyAuthRecord {
                id: "plan-test".into(),
                tier_policy: Some(json!({"group_type":"gemini"})),
                rate_multiplier: 1.0,
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
    let expected: &[&str] = match reply {
        PlanReply::ConnectRefused => &["crag"],
        PlanReply::Rejected | PlanReply::ErrorFrame => &["plan", "crag"],
        _ => &["plan"],
    };
    assert_eq!(hits.lock().unwrap().as_slice(), expected, "{reply:?}");
    let UnifiedExecutionOutcome::Immediate(resp) = outcome else {
        panic!("expected immediate response")
    };
    wait_until_zero_leases(&engine, 3000).await;
    let body = String::from_utf8_lossy(&resp.body);
    if matches!(
        reply,
        PlanReply::ConnectRefused | PlanReply::Rejected | PlanReply::ErrorFrame
    ) {
        assert_eq!(resp.status, StatusCode::OK, "{body}");
        assert!(body.contains("RECOVERED"), "{body}");
        let account = if mode == "auto_fallback" {
            "gem-a"
        } else {
            "gem-b"
        };
        assert_eq!(
            logs.usage.lock().unwrap()[0].final_account_id.as_deref(),
            Some(account)
        );
        return;
    }
    assert_eq!(resp.headers["x-should-retry"], "false");
    assert_eq!(
        resp.status,
        if reply == PlanReply::NoHeaders {
            StatusCode::GATEWAY_TIMEOUT
        } else {
            StatusCode::BAD_GATEWAY
        }
    );
    assert!(
        body.contains("可能已") && body.contains("手动重试"),
        "{body}"
    );
    assert_eq!(
        logs.usage.lock().unwrap()[0].error_code.as_deref(),
        Some("google_ai_plan_submission_uncertain")
    );
}

pub(super) async fn wave3_google_429_stop_loss_and_10m_channel_isolated_ban() {
    use gateway_risk::{GEMINI_429_BLOCK_MESSAGE, UnifiedPreDispatchGate};
    use gateway_store::{
        BanRecord, RefusalPolicySnapshot, RiskDataStore, RiskPrincipal, ViolationEvent,
    };

    struct MemRiskStore {
        snap: Arc<RefusalPolicySnapshot>,
        persisted_session_bans: Mutex<Vec<BanRecord>>,
    }
    #[async_trait]
    impl RiskDataStore for MemRiskStore {
        fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
            Arc::clone(&self.snap)
        }
        async fn find_device_or_session_ban(
            &self,
            _principal: &RiskPrincipal,
        ) -> Result<Option<BanRecord>, StoreError> {
            Ok(None)
        }
        async fn record_violation(
            &self,
            _event: ViolationEvent,
        ) -> Result<Option<BanRecord>, StoreError> {
            Ok(None)
        }
        async fn record_session_ban(
            &self,
            _principal: &RiskPrincipal,
            session_id: &str,
            _request_id: &str,
            reason: &str,
            ttl_ms: u64,
            now_ms: u64,
        ) -> Result<Option<BanRecord>, StoreError> {
            let rec = BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(session_id),
                reason: reason.to_owned(),
                http_status: 400,
                expires_at_ms: Some(now_ms + ttl_ms),
            };
            self.persisted_session_bans
                .lock()
                .unwrap()
                .push(rec.clone());
            Ok(Some(rec))
        }
    }

    let genv_a_hits = Arc::new(AtomicUsize::new(0));
    let genv_a_hits_srv = Arc::clone(&genv_a_hits);
    let genv_a_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let genv_a_addr = genv_a_listener.local_addr().unwrap();
    let genv_a_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = genv_a_listener.accept().await {
            let hits = Arc::clone(&genv_a_hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                hits.fetch_add(1, Ordering::SeqCst);
                                let err_json = Bytes::from_static(
                                    br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted (e.g. check quota)."}}"#,
                                );
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::TOO_MANY_REQUESTS)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(err_json)) },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let genv_b_hits = Arc::new(AtomicUsize::new(0));
    let genv_b_hits_srv = Arc::clone(&genv_b_hits);
    let genv_b_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let genv_b_addr = genv_b_listener.local_addr().unwrap();
    let genv_b_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = genv_b_listener.accept().await {
            let hits = Arc::clone(&genv_b_hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                hits.fetch_add(1, Ordering::SeqCst);
                                let err_json = Bytes::from_static(
                                    br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted."}}"#,
                                );
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::TOO_MANY_REQUESTS)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(err_json)) },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let cvm_hits = Arc::new(AtomicUsize::new(0));
    let cvm_hits_srv = Arc::clone(&cvm_hits);
    let cvm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cvm_addr = cvm_listener.local_addr().unwrap();
    let cvm_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = cvm_listener.accept().await {
            let hits = Arc::clone(&cvm_hits_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            async move {
                                let _ = req.into_body().collect().await;
                                hits.fetch_add(1, Ordering::SeqCst);
                                let ok_json = Bytes::from_static(
                                    br#"{"id":"msg_cl_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"CLAUDE_OK"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":4,"service_tier":"standard","cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":12}}}"#,
                                );
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(ok_json)) },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![
            BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:genv-a"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("genv-a"),
                provider: Provider::Google,
                protocol: None,
                owner_id: Some(CompactString::const_new("owner-w3")),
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
                node_key: CompactString::const_new("gemini_env:genv-b"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("genv-b"),
                provider: Provider::Google,
                protocol: None,
                owner_id: Some(CompactString::const_new("owner-w3")),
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
            BackendNodeConfig {
                node_key: CompactString::const_new("claude_vm:cvm-a"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("cvm-a"),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: Some(CompactString::const_new("owner-w3")),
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
                id: CompactString::const_new("__virtual_gemini__"),
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv-a"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-a"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv-b"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-b"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(5),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("claude_vm:cvm-a"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("cvm-a"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-w3"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap.clone(),
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });
    let default_engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    default_engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-w3-default-off"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "genv-a".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("genv-a"),
            node_key: CompactString::const_new("gemini_env:genv-a"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("genv-a")),
            proxy_url: Some(format!("http://{genv_a_addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    fleet.vms.insert(
        "genv-b".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("genv-b"),
            node_key: CompactString::const_new("gemini_env:genv-b"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("genv-b")),
            proxy_url: Some(format!("http://{genv_b_addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    fleet.vms.insert(
        "cvm-a".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("cvm-a"),
            node_key: CompactString::const_new("claude_vm:cvm-a"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("acct-claude-a")),
            proxy_url: Some(format!("http://{cvm_addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    fleet.routing_raw = serde_json::json!({ "logging": { "mode": "debug" } });
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);

    let default_risk_store = Arc::new(MemRiskStore {
        snap: Arc::new(RefusalPolicySnapshot::default()),
        persisted_session_bans: Mutex::new(Vec::new()),
    });
    let default_pre_gate: Arc<dyn PreDispatchGate> = Arc::new(UnifiedPreDispatchGate::new(
        Arc::clone(&default_risk_store) as Arc<dyn RiskDataStore>,
    ));
    let default_runner = FailoverRunner::new(
        Arc::clone(&default_engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
        default_pre_gate,
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    let default_out = default_runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_gem_429_default_off"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"contents":[{"role":"user","parts":[{"text":"default off probe"}]}]}"#,
            ),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("key_w3_default_off"),
                rate_multiplier: 1.0,
                owner_id: Some(CompactString::const_new("owner-w3")),
                tier_policy: Some(serde_json::json!({ "group_id": 9 })),
                ..ApiKeyAuthRecord::default()
            },
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(default_resp) = default_out else {
        panic!("expected Immediate 429 passthrough when gemini_429_block_enabled is default off");
    };
    assert_eq!(default_resp.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        !String::from_utf8_lossy(&default_resp.body).contains(GEMINI_429_BLOCK_MESSAGE),
        "default-off must NOT emit 10m refusal_guard copy"
    );
    assert!(
        default_risk_store
            .persisted_session_bans
            .lock()
            .unwrap()
            .is_empty(),
        "default-off must NOT persist any 10m Gemini 429 session ban"
    );
    genv_a_hits.store(0, Ordering::SeqCst);
    genv_b_hits.store(0, Ordering::SeqCst);

    let mut opt_in_snap = RefusalPolicySnapshot::default();
    opt_in_snap.settings.insert(
        "refusal_gemini_429_block_enabled".to_owned(),
        serde_json::json!(true),
    );
    opt_in_snap.jev_config = serde_json::json!({ "account_platform_plans": ["google:all"] });
    let risk_store = Arc::new(MemRiskStore {
        snap: Arc::new(opt_in_snap),
        persisted_session_bans: Mutex::new(Vec::new()),
    });
    let pre_gate: Arc<dyn PreDispatchGate> = Arc::new(UnifiedPreDispatchGate::new(Arc::clone(
        &risk_store,
    )
        as Arc<dyn RiskDataStore>));
    let log_sink = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::clone(&log_sink) as Arc<dyn LogSink>,
        pre_gate,
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_w3_ban"),
        rate_multiplier: 1.0,
        owner_id: Some(CompactString::const_new("owner-w3")),
        tier_policy: Some(serde_json::json!({ "group_id": 9 })),
        ..ApiKeyAuthRecord::default()
    };

    let gem_stateless_body = Bytes::from_static(
        br#"{"contents":[{"role":"user","parts":[{"text":"stateless google waf probe"}]}]}"#,
    );
    let out1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_gem_429_1"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: gem_stateless_body.clone(),
            api_key: api_key.clone(),
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
        panic!("expected Immediate 400 refusal_guard");
    };
    assert_eq!(resp1.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        resp1
            .headers
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );
    let resp1_str = String::from_utf8_lossy(&resp1.body);
    assert!(
        resp1_str.contains(GEMINI_429_BLOCK_MESSAGE),
        "expected fixed Google 429 message, got: {resp1_str}"
    );
    assert_eq!(genv_a_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        genv_b_hits.load(Ordering::SeqCst),
        1,
        "first Google 429 cools genv-a and switches to genv-b; second consecutive account 429 triggers poison stop-loss"
    );
    {
        let bans = risk_store.persisted_session_bans.lock().unwrap();
        assert_eq!(bans.len(), 1);
        assert!(
            bans[0].key.starts_with("gemfp_"),
            "expected gemfp_<24hex> stateless session key, got: {}",
            bans[0].key
        );
    }

    let out2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_gem_429_2"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: gem_stateless_body,
            api_key: api_key.clone(),
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp2) = out2 else {
        panic!("expected Stage 3 Immediate 400 refusal_guard");
    };
    assert_eq!(resp2.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        resp2
            .headers
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );
    assert_eq!(
        genv_a_hits.load(Ordering::SeqCst),
        1,
        "Stage 3 ban must block before dialing upstream"
    );
    assert_eq!(genv_b_hits.load(Ordering::SeqCst), 1);

    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("gemini_env:genv-a"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: CompactString::const_new("gemini_env:genv-b"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    let mut shared_hdrs = HeaderMap::new();
    shared_hdrs.insert(
        "x-session-id",
        HeaderValue::from_static("sess_shared_cross_12345"),
    );
    let out3 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_gem_shared_1"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: shared_hdrs.clone(),
            raw_body: Bytes::from_static(
                br#"{"model":"gemini-2.5-pro","stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp3) = out3 else {
        panic!("expected Google 400 refusal_guard");
    };
    assert_eq!(resp3.status, StatusCode::BAD_REQUEST);

    let out_claude = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_claude_shared_2"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: shared_hdrs,
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","stream":false,"max_tokens":64,"messages":[{"role":"user","content":"hello claude"}]}"#,
            ),
            api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_cl) = out_claude else {
        panic!("expected Claude 200 OK");
    };
    assert_eq!(resp_cl.status, StatusCode::OK);
    let cl_json: serde_json::Value = serde_json::from_slice(&resp_cl.body).unwrap();
    assert_eq!(cl_json["usage"]["service_tier"], "standard");
    assert_eq!(
        cl_json["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
        12
    );
    {
        let usage_rows = log_sink.usage.lock().unwrap();
        assert_eq!(
            usage_rows.len(),
            4,
            "both upstream 429 stop-loss and Stage 3 refusal_guard blocks must persist UsageLogRow"
        );
        let r1 = &usage_rows[0];
        assert_eq!(r1.request_id, "req_gem_429_1");
        assert_eq!(r1.status, Some(400));
        assert_eq!(r1.upstream_status, Some(429));
        assert_eq!(r1.error_code.as_deref(), Some("gemini_429_stop_loss"));
        assert_eq!(r1.error_message.as_deref(), Some(GEMINI_429_BLOCK_MESSAGE));
        assert_eq!(
            r1.final_state.as_deref(),
            Some("gemini_429_stop_loss_session")
        );
        assert_eq!(r1.attempt_count, Some(2));
        assert_eq!(r1.via.as_deref(), Some("craggemini"));
        assert_eq!(r1.group_id, Some(9));
        assert_eq!(r1.vm_owner_user_id.as_deref(), Some("owner-w3"));
        let r1_details: serde_json::Value =
            serde_json::from_str(r1.error_details.as_deref().unwrap()).unwrap();
        assert_eq!(r1_details["upstream_status"], 429);
        assert!(
            r1_details["ban_session_id"]
                .as_str()
                .unwrap_or("")
                .starts_with("gemfp_")
        );

        let r2 = &usage_rows[1];
        assert_eq!(r2.request_id, "req_gem_429_2");
        assert_eq!(r2.status, Some(400));
        assert_eq!(r2.upstream_status, None);
        assert_eq!(r2.error_code.as_deref(), Some("gemini_429_stop_loss"));
        assert_eq!(r2.error_message.as_deref(), Some(GEMINI_429_BLOCK_MESSAGE));
        assert_eq!(
            r2.final_state.as_deref(),
            Some("gemini_429_stop_loss_session")
        );
        assert_eq!(r2.via.as_deref(), Some("gemini-429-stop-loss"));
        assert_eq!(r2.attempt_count, Some(0));
        assert_eq!(r2.group_id, Some(9));

        let r3 = &usage_rows[2];
        assert_eq!(r3.request_id, "req_gem_shared_1");
        assert_eq!(r3.status, Some(400));
        assert_eq!(r3.upstream_status, Some(429));
        assert_eq!(r3.error_code.as_deref(), Some("gemini_429_stop_loss"));
        assert_eq!(
            r3.final_state.as_deref(),
            Some("gemini_429_stop_loss_session")
        );

        assert_eq!(usage_rows.last().unwrap().request_id, "req_claude_shared_2");
        assert_eq!(usage_rows.last().unwrap().stream, Some(0));
        assert_eq!(usage_rows.last().unwrap().cache_creation_1h_tokens, 12);

        let attempt_rows = log_sink.attempts.lock().unwrap();
        assert_eq!(
            attempt_rows
                .iter()
                .filter(|a| a.request_id == "req_gem_429_1")
                .count(),
            2,
            "upstream Gemini 429 switch + stop-loss must record both RequestAttemptRows"
        );
        assert_eq!(
            attempt_rows
                .iter()
                .filter(|a| a.request_id == "req_gem_429_2")
                .count(),
            0,
            "Stage 3 pre-dispatch block must not record RequestAttemptRow"
        );

        let debug_rows = log_sink.debug.lock().unwrap();
        let d1 = debug_rows
            .iter()
            .find(|d| d.request_id == "req_gem_429_1")
            .expect("expected debug row for req_gem_429_1");
        let d1_json: serde_json::Value = serde_json::from_str(&d1.record_json).unwrap();
        assert!(!d1_json["inbound_body"].is_null());
        assert!(!d1_json["outbound_body"].is_null());
        assert_eq!(d1_json["response"]["status"], 400);
        let d2 = debug_rows
            .iter()
            .find(|d| d.request_id == "req_gem_429_2")
            .expect("expected debug row for req_gem_429_2");
        let d2_json: serde_json::Value = serde_json::from_str(&d2.record_json).unwrap();
        assert!(!d2_json["inbound_body"].is_null());
        assert_eq!(d2_json["response"]["status"], 400);
    }

    genv_a_srv.abort();
    genv_b_srv.abort();
    cvm_srv.abort();
}

pub(super) async fn unified_responses_compact_is_gemini_only_routes_to_craggemini_and_falls_back_on_404()
 {
    use gateway_proto::wire::openai_responses::decode_compaction_summary;
    use http::{HeaderMap, StatusCode};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicBool, Ordering};

    type CapturedReq = (String, Option<String>, Option<String>, Value);
    let captured: Arc<Mutex<Vec<CapturedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let return_404_on_compact = Arc::new(AtomicBool::new(false));
    let cap_srv = Arc::clone(&captured);
    let r404_srv = Arc::clone(&return_404_on_compact);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap_c = Arc::clone(&cap_srv);
            let r404_c = Arc::clone(&r404_srv);
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let cap = Arc::clone(&cap_c);
                            let r404 = Arc::clone(&r404_c);
                            async move {
                                let path = req.uri().path().to_owned();
                                let compact_hdr = req
                                    .headers()
                                    .get("x-craggemini-compact")
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned);
                                let eph_hdr = req
                                    .headers()
                                    .get("x-craggemini-session-ephemeral")
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned);
                                let raw = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|b| b.to_bytes())
                                    .unwrap_or_default();
                                let val: Value =
                                    serde_json::from_slice(&raw).unwrap_or(Value::Null);
                                cap.lock()
                                    .unwrap()
                                    .push((path.clone(), compact_hdr, eph_hdr, val));
                                let (status, content_type, resp_body) = if path
                                    .ends_with("/responses/compact")
                                    && r404.load(Ordering::SeqCst)
                                {
                                    (
                                        StatusCode::NOT_FOUND,
                                        "application/json",
                                        Bytes::from_static(
                                            br#"{"error":{"code":"not_found","message":"route not found"}}"#,
                                        ),
                                    )
                                } else {
                                    (
                                        StatusCode::OK,
                                        "text/event-stream",
                                        Bytes::from_static(
                                            b"data: {\"responseId\":\"resp_gem_cmp\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Handoff summary OK.\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":7,\"totalTokenCount\":27}}\n\n",
                                        ),
                                    )
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", content_type)
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move {
                                                Ok::<_, Infallible>(Frame::data(resp_body))
                                            },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![BackendNodeConfig {
            node_key: CompactString::const_new("gemini_env:genv-cmp"),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new("genv-cmp"),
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
                node_key: CompactString::const_new("gemini_env:genv-cmp"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("genv-cmp"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: Some(10),
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 1,
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-cmp"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "genv-cmp".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("genv-cmp"),
            node_key: CompactString::const_new("gemini_env:genv-cmp"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("genv-cmp")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let gemini_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_gem_cmp"),
        tier_policy: Some(json!({ "group_type": "gemini" })),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };

    for bad_model in ["claude-sonnet-4-6", "gpt-5.4"] {
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::new(format!("req_reject_{bad_model}")),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
                method: "POST".to_owned(),
                path: "/v1/responses/compact".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": bad_model,
                        "input": [{ "role": "user", "content": "hi" }]
                    }))
                    .unwrap(),
                ),
                api_key: gemini_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected 404 Immediate for {bad_model}");
        };
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
        let err_val: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(err_val["error"]["code"], "unsupported_endpoint");
    }
    assert!(captured.lock().unwrap().is_empty());

    let ok_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_gem_cmp_ok"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
            method: "POST".to_owned(),
            path: "/v1/responses/compact".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "gemini-2.5-pro",
                    "tools": [{ "type": "function", "name": "bash", "parameters": { "type": "object" } }],
                    "input": [{ "role": "user", "content": "Summarize our progress." }]
                }))
                .unwrap(),
            ),
            api_key: gemini_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(ok_resp) = ok_out else {
        panic!("expected Immediate 200 compaction response");
    };
    assert_eq!(ok_resp.status, StatusCode::OK);
    let ok_val: Value = serde_json::from_slice(&ok_resp.body).unwrap();
    assert_eq!(ok_val["object"], "response.compaction");
    assert_eq!(
        decode_compaction_summary(ok_val["output"][0]["encrypted_content"].as_str().unwrap())
            .as_deref(),
        Some("Handoff summary OK.")
    );
    {
        let cap = captured.lock().unwrap();
        assert_eq!(cap.len(), 1);
        assert_eq!(cap[0].0, "/internal/v1/accounts/genv-cmp/responses/compact");
        assert_eq!(cap[0].1.as_deref(), Some("1"));
        assert_eq!(cap[0].2.as_deref(), Some("1"));
        assert!(cap[0].3["body"].get("tools").is_none());
        assert!(cap[0].3.get("conversation_id").is_none());
    }

    return_404_on_compact.store(true, Ordering::SeqCst);
    let fb_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_gem_cmp_fb"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
            method: "POST".to_owned(),
            path: "/responses/compact".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "gemini-2.5-pro",
                    "input": [{ "role": "user", "content": "Fallback turn." }]
                }))
                .unwrap(),
            ),
            api_key: gemini_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(fb_resp) = fb_out else {
        panic!("expected Immediate 200 fallback compaction response");
    };
    assert_eq!(fb_resp.status, StatusCode::OK);
    {
        let cap = captured.lock().unwrap();
        assert_eq!(cap.len(), 3);
        assert_eq!(cap[1].0, "/internal/v1/accounts/genv-cmp/responses/compact");
        assert_eq!(cap[2].0, "/internal/v1/accounts/genv-cmp/messages");
        assert_eq!(cap[2].1.as_deref(), Some("1"));
    }

    srv.abort();
}

pub(super) async fn gemini_non_ban_429_http_and_sse_failover_without_session_ban() {
    use gateway_risk::{GEMINI_429_BLOCK_MESSAGE, UnifiedPreDispatchGate};
    use gateway_store::{
        BanRecord, CredentialLifecycleDelta, EvidenceCaptureInput, RefusalPolicySnapshot,
        RiskDataStore, RiskPrincipal, SidebandObservabilitySink, ViolationEvent,
    };

    #[derive(Default)]
    struct MemObsSink {
        attempt_errors: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl SidebandObservabilitySink for MemObsSink {
        fn record_lifecycle_delta(&self, delta: CredentialLifecycleDelta) {
            if delta.is_attempt_error {
                self.attempt_errors.lock().unwrap().push(delta.slot_id);
            }
        }
        fn record_evidence_capture(&self, _input: EvidenceCaptureInput) {}
        async fn flush(&self) -> Result<usize, StoreError> {
            Ok(0)
        }
    }

    struct MemRiskStore {
        snap: Arc<RefusalPolicySnapshot>,
        bans: Mutex<Vec<BanRecord>>,
        violations: AtomicUsize,
    }
    #[async_trait]
    impl RiskDataStore for MemRiskStore {
        fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
            Arc::clone(&self.snap)
        }
        async fn find_device_or_session_ban(
            &self,
            _principal: &RiskPrincipal,
        ) -> Result<Option<BanRecord>, StoreError> {
            Ok(None)
        }
        async fn record_violation(
            &self,
            _event: ViolationEvent,
        ) -> Result<Option<BanRecord>, StoreError> {
            self.violations.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
        async fn record_session_ban(
            &self,
            _principal: &RiskPrincipal,
            session_id: &str,
            _request_id: &str,
            reason: &str,
            ttl_ms: u64,
            now_ms: u64,
        ) -> Result<Option<BanRecord>, StoreError> {
            let rec = BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(session_id),
                reason: reason.to_owned(),
                http_status: 400,
                expires_at_ms: Some(now_ms + ttl_ms),
            };
            self.bans.lock().unwrap().push(rec.clone());
            Ok(Some(rec))
        }
    }

    #[derive(Clone, Copy, PartialEq)]

    enum Expect {
        FailoverOk,

        StopLoss,

        StopNoSwitch,

        ImageText,
        PolicyRefusal,
    }

    struct Case {
        name: &'static str,
        status: StatusCode,
        content_type: &'static str,
        body: &'static [u8],
        stream_req: bool,
        expect: Expect,
    }
    let cases = [
        Case {
            name: "image_text_only",
            status: StatusCode::BAD_REQUEST,
            content_type: "application/json",
            body: br#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"I am unable to respond under the terms of service (image_generation_blocked).","details":[{"reason":"image_generation_blocked","metadata":{"retryable":false,"failoverable":false}}]}}"#,
            stream_req: false,
            expect: Expect::ImageText,
        },
        Case {
            name: "image_code_in_message_only",
            status: StatusCode::BAD_REQUEST,
            content_type: "application/json",
            body: br#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"I am unable to respond under the terms of service (image_generation_blocked).","details":[{"reason":"invalid_request","metadata":{"retryable":false,"failoverable":false}}]}}"#,
            stream_req: false,
            expect: Expect::PolicyRefusal,
        },
        Case {
            name: "http_individual_quota",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Individual quota reached. Resets in 157h."}}"#,
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "http_cooldown_fast_fail_msg",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"code":"gemini_quota_exhausted","upstream_status":429,"message":"account genv-a is in active quota_exhausted cooldown for model gemini-2.5-pro (consecutive=1, retry_after=120s)"}"#,
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "http_cooldown_fast_fail_flag",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"code":"gemini_quota_exhausted","cooldown_fast_fail":true,"upstream_status":429,"message":"cooling down"}"#,
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "http_cooldown_fast_fail_code_only",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"code":"cooldown_fast_fail","error":"cooling down","status":429}"#,
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "http_pool_overloaded_code_only",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"code":"gemini_pool_overloaded","message":"busy"}"#,
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "http_nested_session_queue_timeout_code_only",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"error":{"code":"session_queue_timeout","message":"queue full"}}"#,
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "http_quoted_cooldown_flag_in_message_still_bans",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted; quoted \"cooldown_fast_fail\":true"}}"#,
            stream_req: false,
            expect: Expect::StopLoss,
        },
        Case {
            name: "sse_raw_envelope_individual_quota",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"code\":\"gemini_quota_exhausted\",\"error\":\"Individual quota reached. Resets in 10h.\",\"status\":429,\"upstream_status\":429,\"message\":\"Individual quota reached. Resets in 10h.\"}\n\n",
            stream_req: true,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "sse_raw_envelope_cooldown_eof_no_blank_line",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"code\":\"gemini_quota_exhausted\",\"cooldown_fast_fail\":true,\"status\":429,\"upstream_status\":429,\"error\":\"cooling down\"}\n",
            stream_req: true,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "sse_raw_envelope_real_google_429_bans",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"code\":\"gemini_quota_exhausted\",\"error\":\"Resource has been exhausted (e.g. check quota).\",\"status\":429,\"upstream_status\":429,\"message\":\"Resource has been exhausted (e.g. check quota).\"}\n\n",
            stream_req: true,
            expect: Expect::StopLoss,
        },
        Case {
            name: "sse_quoted_cooldown_flag_in_message_still_bans",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"Resource has been exhausted; quoted \\\"cooldown_fast_fail\\\":true\"}}\n\n",
            stream_req: true,
            expect: Expect::StopLoss,
        },
        Case {
            name: "sse_json_literal_cooldown_message_still_bans",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"{\\\"cooldown_fast_fail\\\":true}\"}}\n\n",
            stream_req: true,
            expect: Expect::StopLoss,
        },
        Case {
            name: "sse_object_error_type_plus_exempt_code_fails_over",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"error\":{\"type\":\"rate_limit_error\",\"code\":\"cooldown_fast_fail\",\"status\":429,\"message\":\"cooling down\"}}\n\n",
            stream_req: true,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "sse_nonstream_object_error_status_plus_upstream_exempt_code_fails_over",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"upstream_code\":\"pool_exhausted\",\"message\":\"busy\"}}\n\n",
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "http_json_array_cooldown_code_only",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"[{"code":"cooldown_fast_fail","error":"cooling down"}]"#,
            stream_req: false,
            expect: Expect::FailoverOk,
        },
        Case {
            name: "sse_nonstream_real_google_429_bans",
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: b"event: error\ndata: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"Resource has been exhausted (e.g. check quota).\"}}\n\n",
            stream_req: false,
            expect: Expect::StopLoss,
        },
        Case {
            name: "http_metadata_failoverable_false_stops_without_ban",
            status: StatusCode::TOO_MANY_REQUESTS,
            content_type: "application/json",
            body: br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Stopped by kernel metadata","details":[{"metadata":{"failoverable":"false"}}]}}"#,
            stream_req: false,
            expect: Expect::StopNoSwitch,
        },
    ];

    for Case {
        name,
        status: a_status,
        content_type: a_ct,
        body: a_body,
        stream_req: is_stream,
        expect,
    } in cases
    {
        let a_hits = Arc::new(AtomicUsize::new(0));
        let a_hits_srv = Arc::clone(&a_hits);
        let a_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_addr = a_listener.local_addr().unwrap();
        let a_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = a_listener.accept().await {
                let hits = Arc::clone(&a_hits_srv);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let hits = Arc::clone(&hits);
                                async move {
                                    let _ = req.into_body().collect().await;
                                    hits.fetch_add(1, Ordering::SeqCst);
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(a_status)
                                            .header("content-type", a_ct)
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move {
                                                    Ok::<_, Infallible>(Frame::data(
                                                        Bytes::from_static(a_body),
                                                    ))
                                                },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let b_hits = Arc::new(AtomicUsize::new(0));
        let b_hits_srv = Arc::clone(&b_hits);
        let b_status = if expect == Expect::FailoverOk {
            StatusCode::OK
        } else {
            a_status
        };
        let b_ct = if expect == Expect::FailoverOk {
            "text/event-stream"
        } else {
            a_ct
        };
        let b_body = if expect == Expect::FailoverOk {
            Bytes::from_static(
                b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK_FROM_B\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2}}\n\n",
            )
        } else {
            Bytes::from_static(a_body)
        };
        let b_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b_addr = b_listener.local_addr().unwrap();
        let b_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = b_listener.accept().await {
                let hits = Arc::clone(&b_hits_srv);
                let b_body = b_body.clone();
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let hits = Arc::clone(&hits);
                                let b_body = b_body.clone();
                                async move {
                                    let _ = req.into_body().collect().await;
                                    hits.fetch_add(1, Ordering::SeqCst);
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(b_status)
                                            .header("content-type", b_ct)
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move {
                                                    Ok::<_, Infallible>(Frame::data(b_body))
                                                },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let make_node = |id: &'static str, weight: u16| BackendNodeConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new(id),
            provider: Provider::Google,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: weight,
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
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![make_node("genv-a", 10), make_node("genv-b", 5)],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv-a"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-a"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:genv-b"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-b"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(5),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-nb"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });
        let mut fleet = MockFleetStore::default();
        for (id, addr) in [("genv-a", a_addr), ("genv-b", b_addr)] {
            fleet.vms.insert(
                id.to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::from(id),
                    node_key: CompactString::from(format!("gemini_env:{id}")),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(CompactString::from(id)),
                    proxy_url: Some(format!("http://{addr}")),
                    schedulable: true,
                    ..VmRuntimeRecord::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let mut opt_in_snap = RefusalPolicySnapshot::default();
        opt_in_snap.settings.insert(
            "refusal_gemini_429_block_enabled".to_owned(),
            serde_json::json!(true),
        );
        opt_in_snap.jev_config = serde_json::json!({ "account_platform_plans": ["google:all"] });
        let risk_store = Arc::new(MemRiskStore {
            snap: Arc::new(opt_in_snap),
            bans: Mutex::new(Vec::new()),
            violations: AtomicUsize::new(0),
        });
        let pre_gate: Arc<dyn PreDispatchGate> = Arc::new(UnifiedPreDispatchGate::new(Arc::clone(
            &risk_store,
        )
            as Arc<dyn RiskDataStore>));
        let obs_sink = Arc::new(MemObsSink::default());
        let log_sink = Arc::new(MockLogSink::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::clone(&log_sink) as Arc<dyn LogSink>,
            pre_gate,
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        )
        .with_observability(Arc::clone(&obs_sink) as Arc<dyn SidebandObservabilitySink>);
        let mut headers = HeaderMap::new();
        let path = if a_status == StatusCode::BAD_REQUEST {
            headers.insert("x-session-id", HeaderValue::from_static("image-session"));
            "/v1beta/models/gemini-3.1-flash-image:generateContent"
        } else if is_stream {
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        } else {
            "/v1beta/models/gemini-2.5-pro:generateContent"
        };
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req_{name}")),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: path.to_owned(),
                },
                method: "POST".to_owned(),
                path: path.to_owned(),
                headers,
                raw_body: Bytes::from_static(
                    br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
                ),
                api_key: ApiKeyAuthRecord {
                    id: CompactString::const_new("key_nb"),
                    rate_multiplier: 1.0,
                    tier_policy: Some(serde_json::json!({ "group_id": 9 })),
                    ..ApiKeyAuthRecord::default()
                },
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            })
            .await
            .unwrap();

        if matches!(expect, Expect::ImageText | Expect::PolicyRefusal) {
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!("{name}: expected a terminal 400");
            };
            let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
            let upstream: serde_json::Value = serde_json::from_slice(a_body).unwrap();
            assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{name}: {body}");
            assert_eq!(a_hits.load(Ordering::SeqCst), 1, "{name}");
            assert_eq!(b_hits.load(Ordering::SeqCst), 0, "{name}");
            let violations = risk_store.violations.load(Ordering::SeqCst);
            let bans = risk_store.bans.lock().unwrap();
            let class = crate::quota_headers::classify_gemini_upstream_response(
                a_status,
                &HeaderMap::new(),
                Some(std::str::from_utf8(a_body).unwrap()),
                0,
            );
            if expect == Expect::ImageText {
                assert_eq!(body["error"]["message"], upstream["error"]["message"]);
                assert_eq!(resp.headers["x-should-retry"], "false");
                assert_eq!(class.error_class, scheduler_proto::ErrorClass::Client4xx);
                assert!(!class.retryable && !class.retry_same_account && !class.auth_dead);
                assert_eq!(violations, 0);
                assert!(bans.is_empty());
                assert!(obs_sink.attempt_errors.lock().unwrap().is_empty());
                assert_eq!(
                    engine.node_health_snapshot("gemini_env:genv-a"),
                    (0, 0, false, 0)
                );
                assert!(engine.live_snapshot().nodes.iter().all(|n| n.schedulable));
            } else {
                assert_ne!(body["error"]["message"], upstream["error"]["message"]);
                assert_eq!(violations, 1);
                assert_eq!(bans.len(), 1);
                assert_eq!(bans[0].reason, "upstream:unable_to_respond");
                assert_eq!(class.error_class, scheduler_proto::ErrorClass::PermanentBan);
            }
        } else if expect == Expect::FailoverOk {
            assert_eq!(a_hits.load(Ordering::SeqCst), 1, "{name}: genv-a hit");
            assert_eq!(
                b_hits.load(Ordering::SeqCst),
                1,
                "{name}: must fail over to genv-b"
            );
            assert_eq!(
                risk_store.bans.lock().unwrap().len(),
                0,
                "{name}: must never write session ban"
            );
            assert_eq!(
                obs_sink.attempt_errors.lock().unwrap().len(),
                0,
                "{name}: exempt 429 must not increment lifecycle attempt_errors"
            );
            match out {
                UnifiedExecutionOutcome::Immediate(resp) => {
                    assert_eq!(resp.status, StatusCode::OK, "{name}");
                    assert!(
                        String::from_utf8_lossy(&resp.body).contains("OK_FROM_B"),
                        "{name}"
                    );
                }
                UnifiedExecutionOutcome::Stream(mut s) => {
                    assert_eq!(s.status, StatusCode::OK, "{name}");
                    let mut collected = Vec::new();
                    while let Some(chunk) = s.body_rx.recv().await {
                        collected.extend_from_slice(&chunk);
                    }
                    assert!(
                        String::from_utf8_lossy(&collected).contains("OK_FROM_B"),
                        "{name}"
                    );
                }
                UnifiedExecutionOutcome::FallbackToNode => {
                    panic!("{name}: unexpected FallbackToNode");
                }
            }
        } else if expect == Expect::StopNoSwitch {
            assert_eq!(a_hits.load(Ordering::SeqCst), 1, "{name}: genv-a hit");
            assert_eq!(
                b_hits.load(Ordering::SeqCst),
                0,
                "{name}: non-failoverable 429 must not fail over"
            );
            assert_eq!(
                risk_store.bans.lock().unwrap().len(),
                0,
                "{name}: must never write 10m ban on a non-failoverable 429"
            );
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!("{name}: expected Immediate 429 pool_overloaded");
            };
            assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS, "{name}");
            assert!(
                String::from_utf8_lossy(&resp.body)
                    .contains(crate::unified::CLIENT_POOL_BUSY_MESSAGE),
                "{name}"
            );
            assert_eq!(
                log_sink.attempts.lock().unwrap().len(),
                1,
                "{name}: non-failoverable 429 must enqueue one RequestAttemptRow"
            );
        } else {
            assert_eq!(a_hits.load(Ordering::SeqCst), 1, "{name}: genv-a hit");
            assert_eq!(
                b_hits.load(Ordering::SeqCst),
                1,
                "{name}: first Google 429 switches to genv-b; second consecutive account 429 triggers stop-loss"
            );
            assert_eq!(
                risk_store.bans.lock().unwrap().len(),
                1,
                "{name}: repeated Google 429 across 2 distinct accounts must write 10m ban"
            );
            if a_status == StatusCode::TOO_MANY_REQUESTS {
                assert!(
                    !obs_sink.attempt_errors.lock().unwrap().is_empty(),
                    "{name}: real HTTP 429 must record lifecycle attempt_error"
                );
            }
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!("{name}: expected Immediate 400 refusal_guard");
            };
            assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{name}");
            assert!(
                String::from_utf8_lossy(&resp.body).contains(GEMINI_429_BLOCK_MESSAGE),
                "{name}"
            );
            let usage_rows = log_sink.usage.lock().unwrap();
            assert_eq!(
                usage_rows.len(),
                1,
                "{name}: Gemini 429 stop-loss must enqueue UsageLogRow"
            );
            assert_eq!(usage_rows[0].status, Some(400), "{name}");
            assert_eq!(
                usage_rows[0].group_id,
                Some(9),
                "{name}: stop-loss row must carry the key group_id"
            );
            assert_eq!(usage_rows[0].upstream_status, Some(429), "{name}");
            assert_eq!(
                usage_rows[0].error_code.as_deref(),
                Some("gemini_429_stop_loss"),
                "{name}"
            );
            assert_eq!(
                usage_rows[0].final_state.as_deref(),
                Some("gemini_429_stop_loss_session"),
                "{name}"
            );
            assert_eq!(
                log_sink.attempts.lock().unwrap().len(),
                2,
                "{name}: Gemini 429 switch + stop-loss must enqueue both RequestAttemptRows"
            );
        }
        a_srv.abort();
        b_srv.abort();
    }
}

pub(super) async fn unified_gemini_zero_auto_negotiates_acp_custom_agent_from_worker_health_without_routing_flag()
 {
    use serde_json::{Value, json};

    let health_hits = Arc::new(AtomicUsize::new(0));
    let envelopes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (hh, env_srv) = (Arc::clone(&health_hits), Arc::clone(&envelopes));
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (hh, env_c) = (Arc::clone(&hh), Arc::clone(&env_srv));
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let (hh, env_c) = (Arc::clone(&hh), Arc::clone(&env_c));
                            async move {
                                let path = req.uri().path().to_owned();
                                let authed = req
                                    .headers()
                                    .get("x-kin-internal-token")
                                    .and_then(|v| v.to_str().ok())
                                    == Some("tok-auto-caps");
                                let raw = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|b| b.to_bytes())
                                    .unwrap_or_default();
                                let (status, ctype, body) = if path == "/internal/health" {
                                    hh.fetch_add(1, Ordering::SeqCst);
                                    if authed {
                                        (
                                            StatusCode::OK,
                                            "application/json",
                                            Bytes::from(
                                                json!({
                                                    "capabilities": ["streaming", "acp_custom_agent_v1"],
                                                    "protocol_capabilities": { "acp_admission_v1": true }
                                                })
                                                .to_string(),
                                            ),
                                        )
                                    } else {
                                        (StatusCode::UNAUTHORIZED, "application/json", Bytes::from_static(b"{}"))
                                    }
                                } else {
                                    env_c.lock().unwrap().push(
                                        serde_json::from_slice(&raw).unwrap_or(Value::Null),
                                    );
                                    (
                                        StatusCode::OK,
                                        "text/event-stream",
                                        Bytes::from_static(
                                            b"data: {\"responseId\":\"resp_auto\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"AUTO_OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2,\"totalTokenCount\":5}}\n\n",
                                        ),
                                    )
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", ctype)
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(body)) },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let make_runner = |routing_raw: Value| {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-auto-caps"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-auto"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-auto"),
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
                        node_key: CompactString::const_new("gemini_env:genv-auto"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-auto"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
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
        let mut fleet = MockFleetStore {
            routing_raw,
            ..MockFleetStore::default()
        };
        let token_path = PathBuf::from("/virtual/genv-auto/token");
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("tok-auto-caps"));
        fleet.vms.insert(
            "genv-auto".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-auto"),
                node_key: CompactString::const_new("gemini_env:genv-auto"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv-auto")),
                proxy_url: Some(format!("http://{addr}")),
                worker_token_file: Some(token_path),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        )
    };
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_auto_caps"),
        tier_policy: Some(json!({ "group_type": "gemini" })),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let make_ctx = |req_id: &str, forge: bool| {
        let mut body = json!({
            "model": "gemini-4-neon",
            "max_tokens": 64,
            "system": "SYS_AUTO: be terse.",
            "messages": [{ "role": "user", "content": "Reply with exactly: AUTO_OK" }]
        });
        if forge {
            body["custom_agent_profile"] = json!("crag-terminal-agent");
            body["acp_custom_agent_v1"] = json!(false);
            body["target_protocol_capabilities"] = json!({ "acp_custom_agent_v1": false });
        }
        UnifiedRequestContext {
            request_id: CompactString::new(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    let runner = make_runner(json!({
        "compatibility": { "craggemini_persona_preset": "zero" },
        "gemini": { "waf_sanitizer": { "enabled": true } }
    }));
    let out = runner
        .execute_unified(make_ctx("req_auto_1", false))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected immediate non-stream response");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&resp.body).contains("AUTO_OK"));
    let _ = runner
        .execute_unified(make_ctx("req_auto_2", true))
        .await
        .unwrap();
    assert_eq!(
        health_hits.load(Ordering::SeqCst),
        1,
        "worker /internal/health must be probed once and TTL-cached"
    );
    {
        let envs = envelopes.lock().unwrap();
        assert_eq!(envs.len(), 2);
        for env in envs.iter() {
            assert_eq!(env["system_prompt_mode"], "zero", "{env}");
            assert_eq!(env["custom_agent_profile"], "coding-agent", "{env}");
        }
    }

    envelopes.lock().unwrap().clear();
    let runner_off = make_runner(json!({
        "compatibility": { "craggemini_persona_preset": "zero" },
        "gemini": {
            "waf_sanitizer": { "enabled": true },
            "target_protocol_capabilities": { "acp_custom_agent_v1": false }
        }
    }));
    let _ = runner_off
        .execute_unified(make_ctx("req_auto_off", false))
        .await
        .unwrap();
    {
        let envs = envelopes.lock().unwrap();
        assert_eq!(envs.len(), 1);
        assert!(
            envs[0].get("custom_agent_profile").is_none(),
            "explicit acp_custom_agent_v1=false must suppress profile: {}",
            envs[0]
        );
    }

    let before = health_hits.load(Ordering::SeqCst);
    let runner_off_full = make_runner(json!({
        "compatibility": { "craggemini_persona_preset": "official_full" },
        "gemini": { "waf_sanitizer": { "enabled": true } }
    }));
    let _ = runner_off_full
        .execute_unified(make_ctx("req_auto_full", false))
        .await
        .unwrap();
    assert_eq!(health_hits.load(Ordering::SeqCst), before);

    srv.abort();
}

pub(super) async fn gemini_media_options_negotiate_for_new_and_legacy_workers() {
    use serde_json::{Value, json};

    let health_mode = Arc::new(AtomicUsize::new(0));
    let envelopes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (mode_srv, env_srv) = (Arc::clone(&health_mode), Arc::clone(&envelopes));
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (mode, envs) = (Arc::clone(&mode_srv), Arc::clone(&env_srv));
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let (mode, envs) = (Arc::clone(&mode), Arc::clone(&envs));
                            async move {
                                let path = req.uri().path().to_owned();
                                let raw = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|b| b.to_bytes())
                                    .unwrap_or_default();
                                let (status, content_type, body) = if path == "/internal/health" {
                                    let health = match mode.load(Ordering::SeqCst) {
                                        0 => json!({
                                            "capabilities": ["streaming", "native_media_options_v1"],
                                            "protocol_capabilities": {
                                                "native_media_options_runtime_ready": true
                                            }
                                        }),
                                        1 => json!({
                                            "capabilities": ["streaming", "native_media_options_v1"],
                                            "protocol_capabilities": {
                                                "native_media_options_runtime_ready": false
                                            }
                                        }),
                                        3 => json!({
                                            "capabilities": ["streaming", "native_media_options_v1"],
                                            "protocol_capabilities": {
                                                "native_media_options_runtime_ready": null
                                            }
                                        }),
                                        4 => json!({
                                            "capabilities": ["streaming", "native_media_options_v1"],
                                            "protocol_capabilities": {}
                                        }),
                                        _ => json!({"capabilities": ["streaming"]}),
                                    };
                                    (
                                        StatusCode::OK,
                                        "application/json",
                                        Bytes::from(health.to_string()),
                                    )
                                } else {
                                    let envelope =
                                        serde_json::from_slice(&raw).unwrap_or(Value::Null);
                                    let unready = matches!(
                                        mode.load(Ordering::SeqCst),
                                        1 | 3 | 4
                                    );
                                    let has_unready_media_options = envelope
                                        .pointer("/body/contents/0/parts/0")
                                        .is_some_and(|part| {
                                            part.get("audioMetadata").is_some()
                                                || part.get("mediaProcessing").is_some()
                                        });
                                    envs.lock().unwrap().push(envelope);
                                    if unready && has_unready_media_options {
                                        (
                                            StatusCode::BAD_REQUEST,
                                            "application/json",
                                            Bytes::from_static(
                                                br#"{"error":"audio and processing media options require agy 1.6.1"}"#,
                                            ),
                                        )
                                    } else {
                                        (
                                            StatusCode::OK,
                                            "text/event-stream",
                                            Bytes::from_static(
                                                b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"MEDIA_OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2,\"totalTokenCount\":5}}\n\n",
                                            ),
                                        )
                                    }
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", content_type)
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(body)) },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let make_runner = || {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-media-options"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-media-options"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-media-options"),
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
                        node_key: CompactString::const_new("gemini_env:genv-media-options"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-media-options"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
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
        let mut fleet = MockFleetStore {
            routing_raw: json!({
                "compatibility": {"craggemini_persona_preset": "official_full"},
                "gemini": {"waf_sanitizer": {"enabled": true}}
            }),
            ..MockFleetStore::default()
        };
        let token_path = PathBuf::from("/virtual/genv-media-options/token");
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("tok-media-options"));
        fleet.vms.insert(
            "genv-media-options".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-media-options"),
                node_key: CompactString::const_new("gemini_env:genv-media-options"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv-media-options")),
                proxy_url: Some(format!("http://{addr}")),
                worker_token_file: Some(token_path),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        )
    };

    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_media_options"),
        tier_policy: Some(json!({"group_type": "gemini"})),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let path = "/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse";
    let make_body = |with_document: bool| {
        let mut part = json!({
            "inlineData": {"mimeType": "video/mp4", "data": "AQID"},
            "videoMetadata": {"startOffset": "1s", "endOffset": "2s", "fps": 2.0, "contentLayers": ["AUDIO"]},
            "audioMetadata": {"startOffset": "1s", "endOffset": "2s"},
            "mediaResolution": {"level": "MEDIA_RESOLUTION_HIGH"},
            "mediaProcessing": "STATIC"
        });
        if with_document {
            part["documentMetadata"] = json!({"startPage": 2, "endPage": 3});
        }
        json!({"contents": [{"role": "user", "parts": [part]}]})
    };
    let send = |mode: usize, request_id: &'static str, body: Value| {
        health_mode.store(mode, Ordering::SeqCst);
        let runner = make_runner();
        let path = path.to_owned();
        let key = key.clone();
        async move {
            runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::const_new(request_id),
                    endpoint_kind: InboundEndpointKind::Gemini {
                        path_and_query: path.clone(),
                    },
                    method: "POST".to_owned(),
                    path,
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                    api_key: key,
                    client_ip: None,
                    device_id: None,
                })
                .await
                .unwrap()
        }
    };

    let assert_success_fields = |expected_all_fields: bool| {
        let envelopes = envelopes.lock().unwrap();
        let part =
            &envelopes.last().expect("captured worker envelope")["body"]["contents"][0]["parts"][0];
        assert!(part.get("videoMetadata").is_some());
        assert!(part.get("mediaResolution").is_some());
        assert_eq!(part.get("audioMetadata").is_some(), expected_all_fields);
        assert_eq!(part.get("mediaProcessing").is_some(), expected_all_fields);
    };

    for (mode, id, expected_all_fields) in [
        (0, "media_new_ready", true),
        (1, "media_new_runtime_off", false),
        (2, "media_old", false),
        (3, "media_new_runtime_null", false),
        (4, "media_new_runtime_missing", false),
    ] {
        let before = envelopes.lock().unwrap().len();
        let out = send(mode, id, make_body(false)).await;
        let UnifiedExecutionOutcome::Stream(stream) = out else {
            panic!("{id}: video-only media request must reach the worker");
        };
        let _ = collect_rx_bytes(stream.body_rx).await;
        assert_eq!(envelopes.lock().unwrap().len(), before + 1, "{id}");
        assert_success_fields(expected_all_fields);
    }

    for (mode, id) in [(1, "document_runtime_off"), (2, "document_old")] {
        let before = envelopes.lock().unwrap().len();
        let out = send(mode, id, make_body(true)).await;
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("{id}: documentMetadata must be rejected locally");
        };
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{id}");
        assert_eq!(
            resp.headers
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
        assert_eq!(
            envelopes.lock().unwrap().len(),
            before,
            "{id}: no worker retry or account switch"
        );
    }

    srv.abort();
}

pub(super) async fn unified_gemini_zero_freezes_negotiated_acp_caps_per_session_across_worker_changes()
 {
    use serde_json::{Value, json};

    let health_mode = Arc::new(AtomicUsize::new(0));
    let health_hits = Arc::new(AtomicUsize::new(0));
    let envelopes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (hh, env_srv, mode_srv) = (
        Arc::clone(&health_hits),
        Arc::clone(&envelopes),
        Arc::clone(&health_mode),
    );
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (hh, env_c, mode_c) =
                (Arc::clone(&hh), Arc::clone(&env_srv), Arc::clone(&mode_srv));
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| {
                            let (hh, env_c) = (Arc::clone(&hh), Arc::clone(&env_c));
                            let mode = mode_c.load(Ordering::SeqCst);
                            async move {
                                let path = req.uri().path().to_owned();
                                let authed = req
                                    .headers()
                                    .get("x-kin-internal-token")
                                    .and_then(|v| v.to_str().ok())
                                    == Some("tok-auto-caps");
                                let raw = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|b| b.to_bytes())
                                    .unwrap_or_default();
                                let (status, ctype, body) = if path == "/internal/health" {
                                    hh.fetch_add(1, Ordering::SeqCst);
                                    if authed && mode != 0 {
                                        let caps = if mode == 1 {
                                            json!(["streaming", "acp_custom_agent_v1"])
                                        } else {
                                            json!(["streaming"])
                                        };
                                        (
                                            StatusCode::OK,
                                            "application/json",
                                            Bytes::from(
                                                json!({
                                                    "capabilities": caps,
                                                    "protocol_capabilities": { "acp_admission_v1": true }
                                                })
                                                .to_string(),
                                            ),
                                        )
                                    } else if authed {
                                        (StatusCode::SERVICE_UNAVAILABLE, "application/json", Bytes::from_static(b"{}"))
                                    } else {
                                        (StatusCode::UNAUTHORIZED, "application/json", Bytes::from_static(b"{}"))
                                    }
                                } else {
                                    env_c.lock().unwrap().push(
                                        serde_json::from_slice(&raw).unwrap_or(Value::Null),
                                    );
                                    (
                                        StatusCode::OK,
                                        "text/event-stream",
                                        Bytes::from_static(
                                            b"data: {\"responseId\":\"resp_auto\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"AUTO_OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2,\"totalTokenCount\":5}}\n\n",
                                        ),
                                    )
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", ctype)
                                        .body(StreamBody::new(futures_util::stream::once(
                                            async move { Ok::<_, Infallible>(Frame::data(body)) },
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let make_runner = |routing_raw: Value| {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-auto-caps"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:genv-auto"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-auto"),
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
                        node_key: CompactString::const_new("gemini_env:genv-auto"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-auto"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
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
        let mut fleet = MockFleetStore {
            routing_raw,
            ..MockFleetStore::default()
        };
        let token_path = PathBuf::from("/virtual/genv-auto/token");
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("tok-auto-caps"));
        fleet.vms.insert(
            "genv-auto".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("genv-auto"),
                node_key: CompactString::const_new("gemini_env:genv-auto"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("genv-auto")),
                proxy_url: Some(format!("http://{addr}")),
                worker_token_file: Some(token_path),
                schedulable: true,
                ..VmRuntimeRecord::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        )
    };
    let key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_freeze_caps"),
        tier_policy: Some(json!({ "group_type": "gemini" })),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let make_ctx = |req_id: &str, session: &str| {
        let body = json!({
            "model": "gemini-4-neon",
            "max_tokens": 64,
            "system": "SYS_AUTO: be terse.",
            "messages": [
                { "role": "user", "content": "Remember the word AUTO." },
                { "role": "assistant", "content": "Noted." },
                { "role": "user", "content": "Reply with exactly: AUTO_OK" }
            ]
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-claude-code-session-id",
            HeaderValue::from_str(session).unwrap(),
        );
        UnifiedRequestContext {
            request_id: CompactString::new(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: key.clone(),
            client_ip: None,
            device_id: None,
        }
    };
    let last_env = || {
        let envs = envelopes.lock().unwrap();
        let env = envs.last().expect("captured envelope").clone();
        let field = |k: &str| env.get(k).and_then(Value::as_str).map(str::to_owned);
        (field("system_prompt_mode"), field("custom_agent_profile"))
    };
    let legacy_zero = (Some("zero".to_owned()), None);
    let custom_agent = (Some("zero".to_owned()), Some("coding-agent".to_owned()));
    let admission_only = (None, None);
    let runner = make_runner(json!({
        "compatibility": { "craggemini_persona_preset": "zero" },
        "gemini": { "waf_sanitizer": { "enabled": true } }
    }));
    let send = |req_id: &'static str, session: &'static str| {
        let ctx = make_ctx(req_id, session);
        let runner = &runner;
        async move {
            let out = runner.execute_unified(ctx).await.unwrap();
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!("expected immediate non-stream response");
            };
            assert_eq!(resp.status, StatusCode::OK);
        }
    };

    send("req_a1", "sess-freeze-a").await;
    assert_eq!(last_env(), legacy_zero);
    assert_eq!(health_hits.load(Ordering::SeqCst), 1);

    health_mode.store(1, Ordering::SeqCst);
    runner.gemini_client().clear_worker_caps_cache();
    send("req_a2", "sess-freeze-a").await;
    assert_eq!(last_env(), legacy_zero);
    assert_eq!(health_hits.load(Ordering::SeqCst), 1);
    send("req_b1", "sess-freeze-b").await;
    assert_eq!(last_env(), custom_agent);
    assert_eq!(health_hits.load(Ordering::SeqCst), 2);

    health_mode.store(2, Ordering::SeqCst);
    runner.gemini_client().clear_worker_caps_cache();
    send("req_b2", "sess-freeze-b").await;
    assert_eq!(last_env(), custom_agent);
    send("req_c1", "sess-freeze-c").await;
    assert_eq!(last_env(), admission_only);
    send("req_a3", "sess-freeze-a").await;
    assert_eq!(last_env(), legacy_zero);

    health_mode.store(1, Ordering::SeqCst);
    envelopes.lock().unwrap().clear();
    let runner_off = make_runner(json!({
        "compatibility": { "craggemini_persona_preset": "zero" },
        "gemini": {
            "waf_sanitizer": { "enabled": true },
            "target_protocol_capabilities": { "acp_custom_agent_v1": false }
        }
    }));
    let out = runner_off
        .execute_unified(make_ctx("req_off", "sess-freeze-b"))
        .await
        .unwrap();
    assert!(matches!(out, UnifiedExecutionOutcome::Immediate(_)));
    assert_eq!(last_env().1, None);

    srv.abort();
}
