use super::*;

pub(super) async fn unified_non_retryable_error_bridges_live_recent_via_log_sink_without_observability()
 {
    use http::{HeaderMap, StatusCode};
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| async move {
                            let _ = req.into_body().collect().await;
                            let body = Bytes::from_static(
                                br#"{"error":{"type":"invalid_request_error","message":"bad prompt parameter"}}"#,
                            );
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::once(
                                        async move { Ok::<_, Infallible>(Frame::data(body)) },
                                    )))
                                    .unwrap(),
                            )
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
            node_key: CompactString::const_new("gemini_env:genv-err400"),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new("genv-err400"),
            provider: Provider::Google,
            protocol: None,
            owner_id: Some(CompactString::const_new("user_err400")),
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
            id: CompactString::const_new("__virtual_gemini__"),
            members: vec![PoolMemberConfig {
                node_key: CompactString::const_new("gemini_env:genv-err400"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("genv-err400"),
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
        controller_epoch: CompactString::const_new("ep-err400"),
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
        "genv-err400".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("genv-err400"),
            node_key: CompactString::const_new("gemini_env:genv-err400"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("genv-err400")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let log_sink = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::clone(&log_sink) as Arc<dyn LogSink>,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );
    assert!(runner.observability().is_none());

    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_err400"),
        owner_id: Some(CompactString::const_new("user_err400")),
        tier_policy: Some(json!({ "group_type": "gemini" })),
        rate_multiplier: 1.0,
        ..ApiKeyAuthRecord::default()
    };
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_unified_400_live"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "gemini-2.5-pro",
                    "max_tokens": 32,
                    "stream": false,
                    "messages": [{ "role": "user", "content": "hi" }]
                }))
                .unwrap(),
            ),
            api_key,
            client_ip: Some(CompactString::const_new("203.0.113.42")),
            device_id: Some(CompactString::const_new("dev-u400")),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected Immediate 400 error response");
    };
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(
        log_sink.recent.lock().unwrap().is_empty(),
        "terminal error must go through enqueue_usage (which bridges live:recent once) without a duplicate record_live_recent"
    );
    let usage = log_sink.usage.lock().unwrap();
    assert_eq!(
        usage.len(),
        1,
        "non-retryable unified terminal error must enqueue one UsageLogRow even without observability"
    );
    let row = &usage[0];
    let ts_ms = engine.now_ms();
    assert!(ts_ms > 0);
    assert_eq!(row.request_id, "req_unified_400_live");
    assert_eq!(row.user_id.as_deref(), Some("user_err400"));
    assert_eq!(row.status, Some(400));
    assert_eq!(row.upstream_status, Some(400));
    assert_eq!(row.ip_address.as_deref(), Some("203.0.113.42"));
    assert_eq!(row.inbound_device_id.as_deref(), Some("dev-u400"));

    let projected = gateway_store::format_live_recent_from_usage_log(row, ts_ms);
    let parsed: serde_json::Value = serde_json::from_str(&projected.payload_json).unwrap();
    assert_eq!(parsed["owner_user_id"], "user_err400");
    assert_eq!(parsed["ip_address"], "203.0.113.42");
    assert_eq!(parsed["ip"], "203.0.113.42");
    assert_eq!(parsed["client_ip"], "203.0.113.42");
    assert_eq!(parsed["inbound_device_id"], "dev-u400");
    assert_eq!(parsed["in_flight"], false);

    srv.abort();
}

pub(super) async fn unified_blocked_crag_license_writes_usage_log_and_live_recent() {
    use http::{HeaderMap, StatusCode};
    use serde_json::json;

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![BackendNodeConfig {
            node_key: CompactString::const_new("claude_vm:vm-blocked-1"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm-blocked-1"),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: Some(CompactString::const_new("user_blocked_403")),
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
                node_key: CompactString::const_new("claude_vm:vm-blocked-1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-blocked-1"),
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
        controller_epoch: CompactString::const_new("ep-blocked-403"),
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
        "vm-blocked-1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-blocked-1"),
            node_key: CompactString::const_new("claude_vm:vm-blocked-1"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("crag"),
            account_id: Some(CompactString::const_new("acc-blocked-1")),
            schedulable: true,
            proxy_ready: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let log_sink = Arc::new(MockLogSink::default());

    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::clone(&log_sink) as Arc<dyn LogSink>,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::denied(
                "license_binding_mismatch",
            ))),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_blocked_403"),
        owner_id: Some(CompactString::const_new("user_blocked_403")),
        rate_multiplier: 1.5,
        tier_policy: Some(json!({ "group_id": 7 })),
        ..ApiKeyAuthRecord::default()
    };
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_unified_blocked_403"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 32,
                    "stream": false,
                    "messages": [{ "role": "user", "content": "hi" }]
                }))
                .unwrap(),
            ),
            api_key,
            client_ip: Some(CompactString::const_new("198.51.100.7")),
            device_id: Some(CompactString::const_new("dev-blocked-403")),
        })
        .await
        .unwrap();

    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected Immediate 403 blocked response");
    };
    assert_eq!(resp.status, StatusCode::FORBIDDEN);

    let usage_rows = log_sink.usage.lock().unwrap();
    assert_eq!(
        usage_rows.len(),
        1,
        "GatewayError::Blocked must enqueue exactly one UsageLogRow (also bridged to live:recent)"
    );
    let row = &usage_rows[0];
    assert_eq!(row.request_id, "req_unified_blocked_403");
    assert_eq!(row.log_mode.as_deref(), Some("normal"));
    assert_eq!(row.protocol.as_deref(), Some("anthropic.messages"));
    assert_eq!(row.status, Some(403));
    assert_eq!(row.error_code.as_deref(), Some("license_binding_mismatch"));
    assert_eq!(row.final_state.as_deref(), Some("blocked"));
    assert_eq!(row.vm_id.as_deref(), Some("vm-blocked-1"));
    assert_eq!(row.account_id.as_deref(), Some("acc-blocked-1"));
    assert_eq!(row.via.as_deref(), Some("crag-uds"));
    assert_eq!(row.upstream_type, None);
    assert_eq!(row.user_id.as_deref(), Some("user_blocked_403"));
    assert_eq!(row.vm_owner_user_id.as_deref(), Some("user_blocked_403"));
    assert_eq!(row.group_id, Some(7));
    assert_eq!(row.ip_address.as_deref(), Some("198.51.100.7"));
    assert_eq!(row.inbound_device_id.as_deref(), Some("dev-blocked-403"));

    let projected = gateway_store::format_live_recent_from_usage_log(row, engine.now_ms());
    let parsed: serde_json::Value = serde_json::from_str(&projected.payload_json).unwrap();
    assert_eq!(parsed["status"], 403);
    assert_eq!(parsed["error_code"], "license_binding_mismatch");
    assert_eq!(parsed["owner_user_id"], "user_blocked_403");
    assert_eq!(parsed["in_flight"], false);
}

pub(super) async fn unified_request_log_modes_debug_normal_off_and_header_security_boundary() {
    use http::{HeaderMap, HeaderValue, StatusCode};
    use serde_json::{Value, json};

    struct DynamicRoutingFleet {
        endpoints: HashMap<String, Arc<ApiEndpointRecord>>,
        routing_raw: Mutex<Value>,
    }

    impl FleetSnapshotStore for DynamicRoutingFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot {
                version: 2,
                raw: self.routing_raw.lock().unwrap().clone(),
                ..RoutingSnapshot::default()
            })
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
            self.endpoints.get(id).cloned()
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            self.endpoints.values().cloned().collect()
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound(format!(
                "missing token {}",
                path.display()
            )))
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: Request<Incoming>| async move {
                            let raw_bytes = req
                                .into_body()
                                .collect()
                                .await
                                .map(|b| b.to_bytes())
                                .unwrap_or_default();
                            let parsed: Value =
                                serde_json::from_slice(&raw_bytes).unwrap_or(Value::Null);
                            let is_stream =
                                parsed.get("stream").and_then(Value::as_bool).unwrap_or(false);
                            let (content_type, trace, body) = if is_stream {
                                let sse = concat!(
                                    "event: kin_outbound_headers\n",
                                    "data: {\"headers\":{\"x-cli-final\":\"yes\",\"authorization\":\"Bearer sk-ant-cli-secret\"}}\n\n",
                                    "event: message_start\n",
                                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_dbg_sse\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
                                    "event: content_block_start\n",
                                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                    "event: content_block_delta\n",
                                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello-sse\"}}\n\n",
                                    "event: message_delta\n",
                                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n",
                                    "event: message_stop\n",
                                    "data: {\"type\":\"message_stop\"}\n\n"
                                );
                                (
                                    "text/event-stream",
                                    "trace-sse-1",
                                    Bytes::from_static(sse.as_bytes()),
                                )
                            } else {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "id": "msg_dbg_json",
                                        "type": "message",
                                        "role": "assistant",
                                        "model": "claude-sonnet-4-6",
                                        "content": [{ "type": "text", "text": "hello-json" }],
                                        "stop_reason": "end_turn",
                                        "usage": { "input_tokens": 11, "output_tokens": 6 }
                                    }))
                                    .unwrap(),
                                );
                                ("application/json", "trace-json-1", body)
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", content_type)
                                    .header("x-upstream-trace", trace)
                                    .body(StreamBody::new(futures_util::stream::once(
                                        async move {
                                            Ok::<_, Infallible>(Frame::data(body))
                                        },
                                    )))
                                    .unwrap(),
                            )
                        }),
                    )
                    .await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-dbg-log"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("api_endpoint:ep_dbg"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ep_dbg"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: Some(CompactString::const_new("user_dbg_1")),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_api__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("api_endpoint:ep_dbg"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep_dbg"),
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

    let mut endpoints = HashMap::new();
    endpoints.insert(
        "ep_dbg".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep_dbg"),
            node_key: CompactString::const_new("api_endpoint:ep_dbg"),
            base_url: format!("http://{addr}"),
            api_key: "sk-ant-upstream-secret-9999".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    let fleet = Arc::new(DynamicRoutingFleet {
        endpoints,
        routing_raw: Mutex::new(json!({ "logging": { "mode": "debug" } })),
    });
    let fleet_arc: Arc<dyn FleetSnapshotStore> = fleet.clone();
    let auth_store = Arc::new(MockAuthStore::default());
    let log_sink = Arc::new(MockLogSink::default());

    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth_store) as Arc<dyn AuthStore>,
        Arc::clone(&fleet_arc),
        Arc::clone(&log_sink) as Arc<dyn LogSink>,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/nonexistent-crag-uds"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_dbg_1"),
        owner_id: Some(CompactString::const_new("user_dbg_1")),
        rate_multiplier: 1.0,
        tier_policy: Some(json!({
            "category": "api",
            "group_type": "all",
            "permission_tier": "platform",
            "pool_binding_mode": "legacy_scope",
        })),
        ..ApiKeyAuthRecord::default()
    };

    let make_headers = |extra: Option<(&str, &str)>| {
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            HeaderValue::from_static("Bearer sk-kin-client-secret-123456"),
        );
        h.insert(
            "x-api-key",
            HeaderValue::from_static("sk-ant-client-secret-abcdef"),
        );
        h.insert(
            "user-agent",
            HeaderValue::from_static("dbg-test-client/1.0"),
        );
        if let Some((k, v)) = extra {
            h.insert(
                http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    };

    // 1) Operator mode = "debug", Anthropic non-streaming (with image payload & secret headers)
    let img_b64 = "A".repeat(256);
    let non_stream_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 32,
            "stream": false,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "describe image with Bearer sk-kin-inline-secret" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": img_b64 } }
                ]
            }]
        }))
        .unwrap(),
    );
    let out1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_dbg_nonstream"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: make_headers(None),
            raw_body: non_stream_body.clone(),
            api_key: api_key.clone(),
            client_ip: Some(CompactString::const_new("198.51.100.10")),
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
        panic!("expected Immediate response for non-stream request");
    };
    assert_eq!(resp1.status, StatusCode::OK);
    {
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].request_id, "req_dbg_nonstream");
        assert_eq!(usage[0].log_mode.as_deref(), Some("debug"));
        let marks = log_sink.inflight_marks.lock().unwrap();
        assert!(!marks.is_empty());
        assert!(
            marks
                .iter()
                .all(|(_, m)| m.log_mode.as_deref() == Some("debug")),
            "every inflight mark/update must preserve log_mode=debug"
        );
        let debug_rows = log_sink.debug.lock().unwrap();
        assert_eq!(debug_rows.len(), 1);
        assert_eq!(debug_rows[0].request_id, "req_dbg_nonstream");
        assert!(
            !debug_rows[0]
                .record_json
                .contains("sk-kin-client-secret-123456")
        );
        assert!(
            !debug_rows[0]
                .record_json
                .contains("sk-ant-client-secret-abcdef")
        );
        assert!(
            !debug_rows[0]
                .record_json
                .contains("sk-ant-upstream-secret-9999")
        );
        assert!(!debug_rows[0].record_json.contains(&"A".repeat(128)));
        let rec: Value = serde_json::from_str(&debug_rows[0].record_json).unwrap();
        assert!(!debug_rows[0].record_json.contains("sk-kin-inline-secret"));
        assert!(
            rec["inbound_body"]["messages"][0]["content"][1]["source"]["data"].is_null(),
            "base64 image data must be stripped from inbound_body snapshot"
        );
        assert_eq!(
            rec["inbound_body"]["messages"][0]["content"][1]["source"]["bytes"],
            256
        );
        assert_eq!(
            rec["inbound_body"]["messages"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert!(rec["outbound_body"].is_object());
        assert!(rec["outbound_headers"].is_object());
        assert_eq!(rec["response"]["status"], 200);
        assert_eq!(rec["response"]["body"]["content"][0]["text"], "hello-json");
    }

    // 2) Operator mode = "debug", Anthropic native SSE streaming (with cli_final outbound headers)
    let stream_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 32,
            "stream": true,
            "messages": [{ "role": "user", "content": "hi sse" }]
        }))
        .unwrap(),
    );
    let out2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_dbg_anthropic_sse"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: make_headers(None),
            raw_body: stream_body,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut stream2) = out2 else {
        panic!("expected Stream response for Anthropic SSE");
    };
    let mut sse_chunks = Vec::new();
    while let Some(chunk) = stream2.body_rx.recv().await {
        sse_chunks.extend_from_slice(&chunk);
    }
    assert!(String::from_utf8_lossy(&sse_chunks).contains("hello-sse"));
    for _ in 0..40 {
        if log_sink.debug.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(usage.len(), 2);
        assert_eq!(usage[1].request_id, "req_dbg_anthropic_sse");
        assert_eq!(usage[1].log_mode.as_deref(), Some("debug"));
        let debug_rows = log_sink.debug.lock().unwrap();
        assert_eq!(debug_rows.len(), 2);
        assert_eq!(debug_rows[1].request_id, "req_dbg_anthropic_sse");
        assert!(!debug_rows[1].record_json.contains("sk-ant-cli-secret"));
        let rec: Value = serde_json::from_str(&debug_rows[1].record_json).unwrap();
        assert_eq!(rec["outbound_headers_source"], "cli_final");
        assert_eq!(rec["outbound_headers"]["x-cli-final"], "yes");
        assert!(rec["worker_envelope_headers"].is_object());
        assert!(rec["outbound_body"].is_object());
        assert_eq!(rec["response"]["status"], 200);
        assert!(
            rec["response"]["body"]
                .as_str()
                .unwrap()
                .contains("hello-sse")
        );
    }

    // 3) Operator mode = "debug", OpenAI Chat Completions streaming (generic streaming tap)
    let oai_stream_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "stream": true,
            "messages": [{ "role": "user", "content": "hi openai stream" }]
        }))
        .unwrap(),
    );
    let out3 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_dbg_oai_sse"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: make_headers(None),
            raw_body: oai_stream_body,
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut stream3) = out3 else {
        panic!("expected Stream response for OpenAI Chat SSE");
    };
    let mut oai_chunks = Vec::new();
    while let Some(chunk) = stream3.body_rx.recv().await {
        oai_chunks.extend_from_slice(&chunk);
    }
    assert!(String::from_utf8_lossy(&oai_chunks).contains("hello-sse"));
    for _ in 0..40 {
        if log_sink.debug.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let debug_rows = log_sink.debug.lock().unwrap();
        assert_eq!(debug_rows.len(), 3);
        assert_eq!(debug_rows[2].request_id, "req_dbg_oai_sse");
        let rec: Value = serde_json::from_str(&debug_rows[2].record_json).unwrap();
        assert!(rec["outbound_body"].is_object());
        assert!(
            rec["response"]["body"]
                .as_str()
                .unwrap()
                .contains("hello-sse")
        );
    }

    // 4) Operator mode = "normal" + caller `x-kin-debug: 1` (MUST NOT leak outbound_body/outbound_headers)
    *fleet.routing_raw.lock().unwrap() = json!({ "logging": { "mode": "normal" } });
    let out4 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_caller_hdr_dbg"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: make_headers(Some(("x-kin-debug", "1"))),
            raw_body: non_stream_body.clone(),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(out4, UnifiedExecutionOutcome::Immediate(_)));
    {
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(usage.len(), 4);
        assert_eq!(usage[3].request_id, "req_caller_hdr_dbg");
        assert_eq!(usage[3].log_mode.as_deref(), Some("debug"));
        let debug_rows = log_sink.debug.lock().unwrap();
        assert_eq!(debug_rows.len(), 4);
        let rec: Value = serde_json::from_str(&debug_rows[3].record_json).unwrap();
        assert!(rec["inbound_body"].is_object());
        assert_eq!(rec["response"]["body"]["content"][0]["text"], "hello-json");
        assert!(
            rec["outbound_body"].is_null(),
            "caller x-kin-debug must never capture outbound_body when operator mode != debug"
        );
        assert!(
            rec["outbound_headers"].is_null(),
            "caller x-kin-debug must never capture outbound_headers when operator mode != debug"
        );
    }

    // 5) Operator mode = "normal", no debug header -> usage_logs normal, no request_log_debug
    let out5 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_normal_mode"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: make_headers(None),
            raw_body: non_stream_body.clone(),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(out5, UnifiedExecutionOutcome::Immediate(_)));
    {
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(usage.len(), 5);
        assert_eq!(usage[4].request_id, "req_normal_mode");
        assert_eq!(usage[4].log_mode.as_deref(), Some("normal"));
        assert_eq!(log_sink.debug.lock().unwrap().len(), 4);
    }

    // 6) Operator mode = "off" -> no usage_logs, no request_log_debug, no inflight, STILL bills!
    *fleet.routing_raw.lock().unwrap() = json!({ "logging": { "mode": "off" } });
    let deltas_before_off = auth_store.deltas.lock().unwrap().len();
    let marks_before_off = log_sink.inflight_marks.lock().unwrap().len();
    let out6 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_off_mode"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: make_headers(None),
            raw_body: non_stream_body,
            api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(out6, UnifiedExecutionOutcome::Immediate(_)));
    {
        assert_eq!(
            log_sink.usage.lock().unwrap().len(),
            5,
            "logging.mode=off must skip usage_logs"
        );
        assert_eq!(
            log_sink.debug.lock().unwrap().len(),
            4,
            "logging.mode=off must skip request_log_debug"
        );
        assert_eq!(
            log_sink.inflight_marks.lock().unwrap().len(),
            marks_before_off,
            "logging.mode=off must skip mark_inflight"
        );
        assert_eq!(
            auth_store.deltas.lock().unwrap().len(),
            deltas_before_off + 1,
            "logging.mode=off must still record billing delta"
        );
    }

    srv.abort();
}

pub(super) async fn bug_q4_q5_q7_auxiliary_side_call_user_id_isolation_disconnect_and_heartbeat() {
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        NodeType, PoolConfig, PoolMemberConfig, Provider, Role, SystemPromptMode, WeightTierMode,
    };
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Start a mock Anthropic HTTP server supporting both immediate JSON responses and gated SSE streams.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stream_txs: Arc<Mutex<Vec<mpsc::Sender<Bytes>>>> = Arc::new(Mutex::new(Vec::new()));
    let stream_txs_srv = Arc::clone(&stream_txs);
    let req_counter = Arc::new(AtomicUsize::new(0));
    let req_counter_srv = Arc::clone(&req_counter);

    let server = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let txs = Arc::clone(&stream_txs_srv);
            let cnt = Arc::clone(&req_counter_srv);
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let txs = Arc::clone(&txs);
                    let cnt = Arc::clone(&cnt);
                    async move {
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let body_val: serde_json::Value =
                            serde_json::from_slice(&body_bytes).unwrap_or_default();
                        let is_stream = body_val
                            .get("stream")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        cnt.fetch_add(1, Ordering::SeqCst);
                        let (tx, rx) = mpsc::channel::<Bytes>(8);
                        let content_type = if is_stream {
                            let first_chunk = Bytes::from_static(
                                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_q7\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
                            );
                            let _ = tx.send(first_chunk).await;
                            txs.lock().unwrap().push(tx);
                            "text/event-stream"
                        } else {
                            let resp_json = serde_json::json!({
                                "id": "msg_ok",
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-haiku-4-5",
                                "content": [{"type": "text", "text": "Title"}],
                                "stop_reason": "end_turn",
                                "usage": {"input_tokens": 5, "output_tokens": 2}
                            });
                            let _ = tx
                                .send(Bytes::from(serde_json::to_vec(&resp_json).unwrap()))
                                .await;
                            drop(tx);
                            "application/json"
                        };
                        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                            rx.recv()
                                .await
                                .map(|chunk| (Ok::<_, Infallible>(Frame::data(chunk)), rx))
                        });
                        Ok::<_, Infallible>(
                            Response::builder()
                                .header("content-type", content_type)
                                .body(StreamBody::new(stream))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions {
        lease_ttl_ms: 140,
        ..Default::default()
    }));
    engine.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-q47"),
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
                weight_tier: 1,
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                session_queue_max: 16,
                session_queue_timeout_ms: 80,
                system_prompt_mode: SystemPromptMode::Passthrough,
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

    let mut fleet = MockFleetStore {
        routing_raw: serde_json::json!({"compatibility": {"claude_code_only": false}}),
        ..Default::default()
    };
    fleet.endpoints.insert(
        "ep1".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep1"),
            node_key: CompactString::const_new("api_endpoint:ep1"),
            base_url: format!("http://{addr}"),
            api_key: "sk-test".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            delivery_mode: SseMode::Realtime,
            stream_channel_capacity: 8,
            max_accounts_per_request: 1,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );

    let main_sid = "11111111-2222-4333-8444-555555555555";
    let cc_uid = format!(
        "user_{}_account_aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee_session_{main_sid}",
        "a".repeat(64)
    );

    // 1. Start a main streaming Claude Code turn (holds SessionGate on `main_sid`).
    let main_body = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "stream": true,
        "max_tokens": 128,
        "metadata": { "user_id": cc_uid },
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli;"},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
        ],
        "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
        "messages": [{"role": "user", "content": "Run full test suite and analyze failures."}]
    });
    let main_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-main-stream"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&main_body).unwrap()),
            api_key: sample_api_key(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut main_stream) = main_out else {
        panic!("expected main stream");
    };
    let _ = main_stream.body_rx.recv().await.unwrap();
    assert_eq!(engine.health().active_session_gates, 1);

    // 2. [BUG-Q4] Concurrent CC side-call carrying the SAME `main_sid` MUST complete immediately
    //    without blocking on SessionGate (which has only 80ms timeout!).
    let side_body = serde_json::json!({
        "model": "claude-haiku-4-5",
        "stream": false,
        "max_tokens": 64,
        "metadata": { "user_id": cc_uid },
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli;"},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
        ],
        "messages": [{"role": "user", "content": "Generate a concise 4-word title for this active session now."}]
    });
    let side_out = tokio::time::timeout(
        Duration::from_secs(2),
        runner.execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-side-call"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&side_body).unwrap()),
            api_key: sample_api_key(),
            client_ip: None,
            device_id: None,
        }),
    )
    .await
    .expect("side-call must not time out")
    .expect("side-call must bypass SessionGate and succeed");
    assert!(matches!(side_out, UnifiedExecutionOutcome::Immediate(_)));

    // 3. [BUG-Q7 Heartbeat] Active stream survives well past `lease_ttl_ms` (140ms) while
    //    `reap_expired()` runs repeatedly because the pump renews the lease every 35ms!
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert_eq!(
            engine.reap_expired(),
            0,
            "active stream lease must be kept alive by periodic heartbeat"
        );
        assert_eq!(engine.health().active_leases, 1);
        assert_eq!(engine.health().active_session_gates, 1);
    }

    // 4. [BUG-Q7 Disconnect] Dropping `main_stream.body_rx` while upstream is STILL silent
    //    (upstream tx NOT dropped!) MUST immediately release `LeaseGuard` & `SessionGate`
    //    via `tx.closed()` in <500ms (NOT waiting 15s keepalive or 140ms TTL).
    drop(main_stream.body_rx);
    wait_until_zero_leases(&engine, 500).await;
    assert_eq!(engine.health().active_session_gates, 0);

    // 5. [BUG-Q7 Generic stream pump disconnect] Cross-protocol OpenAI Chat -> Anthropic
    //    takes the generic stream pump (`unified.rs:5574`). Dropping `body_rx` while upstream
    //    is silent MUST immediately release lease & SessionGate in <500ms.
    let chat_body = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "stream": true,
        "user": "shared-tenant-user-99",
        "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
        "messages": [
            {"role": "system", "content": "Workspace Alpha."},
            {"role": "user", "content": "Analyze the queue wait timeout issue in detail."}
        ]
    });
    let chat_out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-chat-generic-1"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&chat_body).unwrap()),
            api_key: sample_api_key(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut chat_stream) = chat_out else {
        panic!("expected generic stream");
    };
    let _ = chat_stream.body_rx.recv().await.unwrap();
    // Derived stateless Claude sessions decouple cache affinity from strict SessionGate FIFO
    // by default (matching Gemini & Codex), while holding an active lease.
    assert_eq!(engine.health().active_leases, 1);
    assert_eq!(engine.health().active_session_gates, 0);

    // 6. [BUG-Q5 + Q6] A second concurrent OpenAI Chat request sharing the SAME `"user"`
    //    field (`shared-tenant-user-99`) AND same opening prompt, but DIFFERENT system prompt,
    //    MUST NOT collide on SessionGate and MUST succeed concurrently!
    let chat_body_2 = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "stream": false,
        "user": "shared-tenant-user-99",
        "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
        "messages": [
            {"role": "system", "content": "Workspace Beta."},
            {"role": "user", "content": "Analyze the queue wait timeout issue in detail."}
        ]
    });
    let chat_out_2 = tokio::time::timeout(
        Duration::from_secs(2),
        runner.execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-chat-generic-2"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&chat_body_2).unwrap()),
            api_key: sample_api_key(),
            client_ip: None,
            device_id: None,
        }),
    )
    .await
    .expect("second workspace with same body.user must not block")
    .expect("second workspace must succeed");
    assert!(matches!(chat_out_2, UnifiedExecutionOutcome::Immediate(_)));

    // Drop generic stream client -> immediate lease release via `tx.closed()`.
    drop(chat_stream.body_rx);
    wait_until_zero_leases(&engine, 500).await;
    assert_eq!(engine.health().active_session_gates, 0);

    // 6b. Explicit `x-session-id` on generic OpenAI Chat -> Anthropic stream holds SessionGate
    //     and releases BOTH lease & SessionGate immediately when client disconnects.
    let mut explicit_hdrs = HeaderMap::new();
    explicit_hdrs.insert(
        "x-session-id",
        HeaderValue::from_static("explicit-generic-chat-sid-1"),
    );
    let chat_out_explicit = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-chat-generic-explicit"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: explicit_hdrs,
            raw_body: Bytes::from(serde_json::to_vec(&chat_body).unwrap()),
            api_key: sample_api_key(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut explicit_stream) = chat_out_explicit else {
        panic!("expected generic explicit stream");
    };
    let _ = explicit_stream.body_rx.recv().await.unwrap();
    assert_eq!(engine.health().active_leases, 1);
    assert_eq!(engine.health().active_session_gates, 1);
    drop(explicit_stream.body_rx);
    wait_until_zero_leases(&engine, 500).await;
    assert_eq!(engine.health().active_session_gates, 0);

    drop(stream_txs);
    server.abort();
}

/// #4496: a Codex WebSocket turn carries its quota reading as an in-stream
/// `codex.rate_limits` frame (the kernel forwards it as `event: response`), while the response
/// headers are absent or describe the socket's opening turn. Both the scheduler quota state and
/// `codex_slot_runtime` must take the frame's reading, for streaming and non-streaming clients.
pub(super) async fn codex_in_stream_rate_limit_frames_update_scheduler_and_runtime_over_stale_headers()
 {
    let tmp_dir = std::env::temp_dir().join(format!(
        "vm2api-codex-ratelimit-frame-{}",
        std::process::id() ^ 0x4496
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(tmp_dir.join("vms").join("vm-ws")).unwrap();
    let sock = tmp_dir.join("vms").join("vm-ws").join("codex.sock");

    // Every turn returns stale opening headers (5h 90% / 7d 100%) and, in-stream, the turn's
    // real reading split over two frames: a full one, then a partial 5h update.
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |_req: Request<Incoming>| async move {
                            let sse = concat!(
                                "event: response\n",
                                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ws\"}}\n\n",
                                "event: response\n",
                                "data: {\"type\":\"codex.rate_limits\",\"plan_type\":\"plus\",\"rate_limits\":{\"primary\":{\"used_percent\":41,\"window_minutes\":10080,\"reset_at\":4102444800},\"secondary\":{\"used_percent\":20,\"window_minutes\":300,\"reset_at\":4102440000}},\"credits\":{\"has_credits\":true,\"unlimited\":false,\"balance\":\"7\"}}\n\n",
                                "event: response\n",
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                                "event: response\n",
                                "data: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"secondary\":{\"used_percent\":22}}}\n\n",
                                "event: response\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ws\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                            );
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .header("x-codex-primary-used-percent", "100")
                                    .header("x-codex-primary-window-minutes", "10080")
                                    .header("x-codex-secondary-used-percent", "90")
                                    .header("x-codex-secondary-window-minutes", "300")
                                    .body(http_body_util::Full::new(Bytes::from(sse)))
                                    .unwrap(),
                            )
                        }),
                    )
                    .await;
            });
        }
    });

    let node_key = CompactString::const_new("codex_vm:vm-ws");
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-codex-rl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: node_key.clone(),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("vm-ws"),
                provider: Provider::Openai,
                protocol: Some(CompactString::const_new("openai_responses")),
                owner_id: None,
                plan_tier: Some(CompactString::const_new("plus")),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 2,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: Some(CompactString::const_new("acct-ws")),
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![PoolMemberConfig {
                    node_key: node_key.clone(),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("vm-ws"),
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

    let mut fleet_inner = MockFleetStore::default();
    fleet_inner.vms.insert(
        "vm-ws".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-ws"),
            node_key: node_key.clone(),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("codex_uds"),
            kernel_socket: Some(sock.clone()),
            schedulable: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_inner);
    let api_direct = Arc::new(ApiDirectClient::default());
    let persist_events = Arc::new(Mutex::new(Vec::<CodexRuntimePersistEvent>::new()));
    let persist_hook = Arc::clone(&persist_events);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            tmp_dir.clone(),
            Arc::clone(&fleet),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::clone(&api_direct),
    )
    .with_codex_client(Arc::new(CodexUdsClient::new(
        tmp_dir.clone(),
        Arc::clone(&fleet),
        api_direct,
    )))
    .with_codex_runtime_persist_hook(Arc::new(move |ev| {
        persist_hook.lock().unwrap().push(ev);
    }));

    let ctx = |id: &'static str, stream: bool| UnifiedRequestContext {
        request_id: CompactString::const_new(id),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from(format!(
            r#"{{"model":"gpt-5.4","input":"hello","stream":{stream}}}"#
        )),
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("k-1"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        },
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: None,
    };
    let assert_frame_reading = |label: &str| {
        let live = engine.live_snapshot();
        let n = live.nodes.iter().find(|n| n.node_key == node_key).unwrap();
        assert!(
            (n.quota_util_5h_pct - 22.0).abs() < 0.01,
            "{label}: 5h = {}",
            n.quota_util_5h_pct
        );
        assert!(
            (n.quota_util_7d_pct - 41.0).abs() < 0.01,
            "{label}: 7d = {}",
            n.quota_util_7d_pct
        );
        let [s5, s7] = engine.node_quota_samples(&node_key, "acct-ws");
        let (s5, s7) = (s5.expect("5h sample"), s7.expect("7d sample"));
        assert!((s5.used_pct - 22.0).abs() < 0.01, "{label}");
        assert_eq!(s5.reset_ms, Some(4_102_440_000_000), "{label}");
        assert!((s7.used_pct - 41.0).abs() < 0.01, "{label}");
        assert_eq!(s7.reset_ms, Some(4_102_444_800_000), "{label}");
        // The last persisted event (write-behind merges in order) carries the frame reading.
        let events = persist_events.lock().unwrap();
        let last = events.last().expect("persist event");
        assert_eq!(last.vm_id.as_str(), "vm-ws");
        assert_eq!(last.used_5h_pct, Some(22.0), "{label}");
        assert_eq!(last.used_7d_pct, Some(41.0), "{label}");
        assert_eq!(last.reset_5h_at_ms, Some(4_102_440_000_000), "{label}");
        assert_eq!(last.extra_patch["codex_secondary_window_minutes"], 300);
        let credits = last.credits.as_ref().expect("credits");
        assert_eq!(credits.balance.as_deref(), Some("7"));
    };

    // Non-streaming client.
    let out = runner
        .execute_unified(ctx("req-rl-1", false))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected Immediate, got {out:?}");
    };
    assert_eq!(resp.status, StatusCode::OK);
    wait_until_zero_leases(&engine, 1000).await;
    assert_frame_reading("non-stream");
    assert!(persist_events.lock().unwrap().len() >= 3);

    // Streaming client.
    persist_events.lock().unwrap().clear();
    let out = runner.execute_unified(ctx("req-rl-2", true)).await.unwrap();
    let UnifiedExecutionOutcome::Stream(resp) = out else {
        panic!("expected Stream, got {out:?}");
    };
    let body = collect_rx_bytes(resp.body_rx).await;
    assert!(String::from_utf8_lossy(&body).contains("response.completed"));
    wait_until_zero_leases(&engine, 1000).await;
    assert_frame_reading("stream");

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

pub(super) async fn codex_per_slot_401_token_expired_refreshes_and_replays_once_while_shared_skips()
{
    let tmp_dir = std::env::temp_dir().join(format!(
        "vm2api-codex-401-test-{}",
        std::process::id() ^ 0x5a5a
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(tmp_dir.join("vms").join("vm-perslot")).unwrap();
    std::fs::create_dir_all(tmp_dir.join("vms").join("run")).unwrap();

    let per_slot_sock = tmp_dir.join("vms").join("vm-perslot").join("codex.sock");
    let shared_sock = tmp_dir
        .join("vms")
        .join("run")
        .join("codex-shared-kernel.sock");

    // Mock Codex per-slot kernel UDS server: 1st request returns 401 token_expired,
    // 2nd request on same slot returns 200 SSE with x-codex-* quota/credits headers.
    let hit_counter = Arc::new(AtomicUsize::new(0));
    let listener = UnixListener::bind(&per_slot_sock).unwrap();
    let hit_srv = Arc::clone(&hit_counter);
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hit_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |_req: Request<Incoming>| {
                            let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                            async move {
                                let resp = if n == 1 {
                                    let body = Bytes::from_static(
                                        br#"{"error":{"code":"token_expired","message":"Provided authentication token is expired"}}"#,
                                    );
                                    Response::builder()
                                        .status(StatusCode::UNAUTHORIZED)
                                        .header("content-type", "application/json")
                                        .body(http_body_util::Full::new(body))
                                        .unwrap()
                                } else {
                                    let sse = concat!(
                                        "event: response.completed\n",
                                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                                    );
                                    let body = Bytes::from(sse);
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/event-stream")
                                        .header("x-codex-primary-used-percent", "35")
                                        .header("x-codex-primary-window-minutes", "300")
                                        .header("x-codex-credits-has-credits", "true")
                                        .header("x-codex-credits-unlimited", "false")
                                        .header("x-codex-credits-balance", "9.75")
                                        .body(http_body_util::Full::new(body))
                                        .unwrap()
                                };
                                Ok::<_, Infallible>(resp)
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
            node_key: CompactString::const_new("codex_vm:vm-perslot"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("vm-perslot"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai_responses")),
            owner_id: None,
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 10,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 2,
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
                node_key: CompactString::const_new("codex_vm:vm-perslot"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("vm-perslot"),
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
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-codex"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });

    let mut fleet_inner = MockFleetStore::default();
    let vm_perslot = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-perslot"),
        node_key: CompactString::const_new("codex_vm:vm-perslot"),
        status: CompactString::const_new("running"),
        dataplane: CompactString::const_new("codex_uds"),
        kernel_socket: Some(per_slot_sock.clone()),
        schedulable: true,
        ..Default::default()
    };
    let vm_shared = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-shared"),
        node_key: CompactString::const_new("codex_vm:vm-shared"),
        status: CompactString::const_new("running"),
        dataplane: CompactString::const_new("codex_uds"),
        kernel_socket: Some(shared_sock.clone()),
        schedulable: true,
        ..Default::default()
    };
    fleet_inner
        .vms
        .insert("vm-perslot".into(), Arc::new(vm_perslot.clone()));
    fleet_inner
        .vms
        .insert("vm-shared".into(), Arc::new(vm_shared.clone()));
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_inner);

    let api_direct = Arc::new(ApiDirectClient::default());
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp_dir.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let crag_client = Arc::new(CragUdsClient::new(
        tmp_dir.clone(),
        Arc::clone(&fleet),
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
    ));

    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_hook = Arc::clone(&refresh_calls);
    let persist_events = Arc::new(Mutex::new(Vec::<CodexRuntimePersistEvent>::new()));
    let persist_events_hook = Arc::clone(&persist_events);

    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        crag_client,
        api_direct,
    )
    .with_codex_client(codex_client)
    .with_codex_runtime_persist_hook(Arc::new(move |ev| {
        persist_events_hook.lock().unwrap().push(ev);
    }))
    .with_codex_per_slot_refresh_hook(Arc::new(move |_vm_id, _grant| {
        let calls = Arc::clone(&refresh_calls_hook);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            CodexAccessRefreshOutcome::Rotated
        })
    }));

    // 1. Shared kernel target MUST NEVER invoke host-side OAuth refresh hook!
    let shared_res = runner
        .refresh_codex_per_slot_if_eligible(&vm_shared, &Default::default())
        .await;
    assert!(matches!(
        shared_res,
        CodexAccessRefreshOutcome::Skipped { ref reason }
            if reason.as_str() == "shared_kernel_single_writer"
    ));
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);

    // 2. Per-slot Codex request hitting 401 token_expired refreshes once and replays on same slot to 200.
    let body = Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello","stream":false}"#);
    let ctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-codex-401"),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        method: "POST".to_owned(),
        path: "/v1/responses".to_owned(),
        headers: HeaderMap::new(),
        raw_body: body,
        api_key: ApiKeyAuthRecord {
            id: CompactString::const_new("k-1"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        },
        client_ip: Some(CompactString::const_new("127.0.0.1")),
        device_id: None,
    };
    let out = runner.execute_unified(ctx).await.expect("unified ok");
    match out {
        UnifiedExecutionOutcome::Immediate(resp) => {
            assert_eq!(resp.status, StatusCode::OK);
        }
        _ => panic!("expected Immediate 200 response after 401 refresh replay"),
    }
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(hit_counter.load(Ordering::SeqCst), 2);

    let recorded = persist_events.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].vm_id.as_str(), "vm-perslot");
    assert_eq!(recorded[0].used_5h_pct, Some(35.0));
    assert!(
        recorded[0]
            .credits
            .as_ref()
            .is_some_and(CodexCreditsHeaders::is_spendable)
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn codex_passive_degradation_observes_upstream_before_sanitization_and_avoids_sol_luna_false_positives()
 {
    use http_body_util::BodyExt as _;
    use hyper::body::Incoming;
    use hyper::server::conn::http1 as hyper_http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use serde_json::{Value, json};
    use std::convert::Infallible;
    use tokio::net::UnixListener;

    let suffix: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    let tmp_dir = std::path::PathBuf::from("/tmp").join(format!("v2deg-{suffix}"));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(tmp_dir.join("vms").join("vm-deg-e2e")).unwrap();
    let sock = tmp_dir.join("vms").join("vm-deg-e2e").join("codex.sock");

    // Mock upstream Codex UDS server returning realistic OpenAI headers & SSE frames
    // per requested model (`gpt-6.3-astra` degraded, `gpt-6.1-sol` normal with top_p=0.98,
    // `gpt-6-luna` direct with top_p=0.98 and no safety-buffering header).
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = hyper_http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req: Request<Incoming>| async move {
                            let bytes = req
                                .into_body()
                                .collect()
                                .await
                                .map(|b| b.to_bytes())
                                .unwrap_or_default();
                            let req_val: Value =
                                serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                            let model = req_val
                                .get("model")
                                .or_else(|| req_val.pointer("/body/model"))
                                .and_then(Value::as_str)
                                .unwrap_or("gpt-6.3-astra")
                                .to_owned();
                            let sse = format!(
                                "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_1\",\"model\":\"{model}\",\"top_p\":0.98}}}}\n\nevent: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_1\",\"model\":\"{model}\",\"top_p\":0.98,\"status\":\"completed\",\"output\":[{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"ok\"}}]}}],\"usage\":{{\"input_tokens\":8,\"output_tokens\":2}}}}}}\n\n"
                            );
                            let mut builder = Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("x-codex-transport", "http-sse")
                                .header("x-request-id", "req_upstream_e2e");
                            if model == "gpt-6.1-sol" {
                                builder = builder
                                    .header("x-codex-safety-buffering-enabled", "true")
                                    .header("x-codex-safety-buffering-faster-model", "gpt-6-luna");
                            }
                            let resp = builder
                                .body(http_body_util::Full::new(Bytes::from(sse)))
                                .unwrap();
                            Ok::<_, Infallible>(resp)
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
            node_key: CompactString::const_new("codex_vm:vm-deg-e2e"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("vm-deg-e2e"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai_responses")),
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
                node_key: CompactString::const_new("codex_vm:vm-deg-e2e"),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("vm-deg-e2e"),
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
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-deg-e2e"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });

    let mut fleet_inner = MockFleetStore {
        routing_raw: json!({
            "logging": { "mode": "debug" }
        }),
        ..MockFleetStore::default()
    };
    fleet_inner.vms.insert(
        "vm-deg-e2e".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-deg-e2e"),
            node_key: CompactString::const_new("codex_vm:vm-deg-e2e"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("codex_uds"),
            kernel_socket: Some(sock),
            schedulable: true,
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_inner);
    let log_sink = Arc::new(MockLogSink::default());
    let api_direct = Arc::new(ApiDirectClient::default());
    let codex_client = Arc::new(CodexUdsClient::new(
        tmp_dir.clone(),
        Arc::clone(&fleet),
        Arc::clone(&api_direct),
    ));
    let crag_client = Arc::new(CragUdsClient::new(
        tmp_dir.clone(),
        Arc::clone(&fleet),
        Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
    ));

    let passive_events = Arc::new(Mutex::new(Vec::<crate::CodexDegradedPassiveEvent>::new()));
    let passive_hook_events = Arc::clone(&passive_events);

    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        log_sink.clone() as Arc<dyn LogSink>,
        Arc::new(NoopPreDispatchGate),
        crag_client,
        api_direct,
    )
    .with_codex_client(codex_client)
    .with_codex_degraded_passive_hook(Arc::new(move |ev| {
        passive_hook_events.lock().unwrap().push(ev);
    }));

    let run_req = |req_id: &'static str, model: &str| {
        let body = Bytes::from(
            serde_json::to_vec(&json!({
                "model": model,
                "input": "hello",
                "stream": false
            }))
            .unwrap(),
        );
        UnifiedRequestContext {
            request_id: CompactString::const_new(req_id),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: body,
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("k-deg"),
                rate_multiplier: 1.0,
                ..ApiKeyAuthRecord::default()
            },
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: None,
        }
    };

    // 1. Degraded gpt-6.3-astra (safety-buffering absent + top_p=0.98) -> passive hook fires degraded=true + logged
    let out1 = runner
        .execute_unified(run_req("req-astra-deg", "gpt-6.3-astra"))
        .await
        .expect("astra ok");
    let UnifiedExecutionOutcome::Immediate(resp1) = out1 else {
        panic!("expected immediate response");
    };
    assert_eq!(resp1.status, StatusCode::OK);
    assert!(
        resp1
            .headers
            .get("x-codex-safety-buffering-enabled")
            .is_none(),
        "downstream headers stay sanitized"
    );

    // 2. Normal gpt-6.1-sol (safety-buffering=true + native top_p=0.98) -> passive hook fires degraded=false (NO false positive!)
    let out2 = runner
        .execute_unified(run_req("req-sol-ok", "gpt-6.1-sol"))
        .await
        .expect("sol ok");
    assert!(matches!(out2, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK));

    // 3. Direct gpt-6-luna (no safety-buffering + native top_p=0.98) -> passive hook does NOT fire at all!
    let out3 = runner
        .execute_unified(run_req("req-luna-direct", "gpt-6-luna"))
        .await
        .expect("luna ok");
    assert!(matches!(out3, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK));

    {
        let evs = passive_events.lock().unwrap();
        assert_eq!(
            evs.len(),
            2,
            "only astra and sol emit passive events; luna is ignored"
        );
        assert_eq!(evs[0].vm_id, "vm-deg-e2e");
        assert_eq!(evs[0].request_id, "req-astra-deg");
        assert!(evs[0].observation.degraded);
        assert_eq!(
            evs[0].observation.reason,
            "safety_buffering_absent_and_top_p_098"
        );
        assert_eq!(evs[0].observation.observed_top_p, Some(0.98));

        assert_eq!(evs[1].request_id, "req-sol-ok");
        assert!(
            !evs[1].observation.degraded,
            "normal sol with top_p=0.98 must not false-positive"
        );
        assert_eq!(evs[1].observation.reason, "safety_buffering_enabled");
    }

    {
        let usage = log_sink.usage.lock().unwrap();
        assert_eq!(usage.len(), 3);
        let astra_row = usage
            .iter()
            .find(|r| r.request_id == "req-astra-deg")
            .unwrap();
        let err_det: Value =
            serde_json::from_str(astra_row.error_details.as_deref().unwrap()).unwrap();
        assert_eq!(err_det["codex_degraded"], true);
        assert_eq!(err_det["codex_observed_top_p"], 0.98);

        let sol_row = usage.iter().find(|r| r.request_id == "req-sol-ok").unwrap();
        assert!(
            sol_row.error_details.is_none(),
            "healthy sol must not populate error_details"
        );
        let luna_row = usage
            .iter()
            .find(|r| r.request_id == "req-luna-direct")
            .unwrap();
        assert!(
            luna_row.error_details.is_none(),
            "direct luna must not populate error_details"
        );

        let debug = log_sink.debug.lock().unwrap();
        let astra_dbg = debug
            .iter()
            .find(|r| r.request_id == "req-astra-deg")
            .unwrap();
        let rec: Value = serde_json::from_str(&astra_dbg.record_json).unwrap();
        assert_eq!(rec["hop_meta"]["codex_degradation"]["degraded"], true);
    }

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

/// `evidence.snapshot_enabled` only gates what an ordinary success leaves behind.
#[test]
fn successful_requests_leave_a_snapshot_only_when_enabled() {
    use gateway_store::{
        CredentialLifecycleDelta, EvidenceCaptureInput, SidebandObservabilitySink,
    };
    use serde_json::json;

    struct Sink {
        snapshots: bool,
        captured: Mutex<Vec<EvidenceCaptureInput>>,
    }
    #[async_trait]
    impl SidebandObservabilitySink for Sink {
        fn record_lifecycle_delta(&self, _: CredentialLifecycleDelta) {}
        fn record_evidence_capture(&self, input: EvidenceCaptureInput) {
            self.captured.lock().unwrap().push(input);
        }
        fn captures_session_snapshots(&self) -> bool {
            self.snapshots
        }
        async fn flush(&self) -> Result<usize, StoreError> {
            Ok(0)
        }
    }

    let row = |id: &str, status: i32| UsageLogRow {
        request_id: id.to_owned(),
        session_id: Some("sess-1".to_owned()),
        account_id: Some("acc-1".to_owned()),
        status: Some(status),
        ..Default::default()
    };
    let rows = [
        row("ok", 200),
        UsageLogRow {
            final_state: Some("refusal".to_owned()),
            ..row("refused", 200)
        },
        UsageLogRow {
            error_code: Some("oauth_revoked".to_owned()),
            ..row("revoked", 401)
        },
    ];
    let body = json!({ "messages": [{ "role": "user", "content": "hi" }] });
    for (snapshots, want) in [
        (false, vec!["refused:refusal", "revoked:auth_event"]),
        (
            true,
            vec![
                "ok:session_snapshot",
                "refused:refusal",
                "revoked:auth_event",
            ],
        ),
    ] {
        let sink = Arc::new(Sink {
            snapshots,
            captured: Mutex::default(),
        });
        let obs: Arc<dyn SidebandObservabilitySink> = sink.clone();
        for row in &rows {
            crate::failover::emit_sideband_observability(&obs, row, 0, Some(&body));
        }
        let captured = sink.captured.lock().unwrap();
        let got: Vec<String> = captured
            .iter()
            .map(|c| format!("{}:{}", c.request_id, c.kind))
            .collect();
        assert_eq!(got, want, "snapshot_enabled={snapshots}");
        for (c, row) in captured.iter().rev().zip(rows.iter().rev()) {
            assert_eq!(c.inbound_body_json, body);
            assert_eq!(c.summary_json, serde_json::to_value(row).unwrap());
        }
    }
}
