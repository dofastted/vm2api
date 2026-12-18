//! AFO buyer-scope / gemini_mock failover tests (moved out of the inline `mod tests` in
//! `lib.rs` when v2.0.228 split gateway-upstream tests into `src/tests/*.rs`).

use super::*;

#[tokio::test]
async fn afo_buyer_scope_routes_to_afo_tagged_supplier_and_platform_vms_and_fails_closed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = r#"{"id":"msg_afo_ok","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"afo-buyer-routed"}],"stop_reason":"end_turn","usage":{"input_tokens":8,"output_tokens":3}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let build_engine = |nodes: Vec<(&str, Option<&str>)>| -> Arc<SchedulerEngine> {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        let mut node_cfgs = Vec::new();
        let mut members = Vec::new();
        for (idx, (vm_id, owner)) in nodes.into_iter().enumerate() {
            let nk = CompactString::from(format!("claude_vm:{vm_id}"));
            node_cfgs.push(BackendNodeConfig {
                node_key: nk.clone(),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(vm_id),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: owner.map(CompactString::from),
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
            });
            members.push(PoolMemberConfig {
                node_key: nk,
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(vm_id),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: (idx as i32) + 1,
            });
        }
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: node_cfgs,
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members,
                ..Default::default()
            }],
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-afo"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });
        engine
    };

    let make_http_mock_vm = |id: &str, owner: Option<&str>| -> Arc<VmRuntimeRecord> {
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::from(id),
            node_key: CompactString::from(format!("claude_vm:{id}")),
            status: CompactString::const_new("active"),
            dataplane: CompactString::const_new("http_mock"),
            proxy_url: Some(format!("http://{addr}")),
            proxy_ready: true,
            owner_id: owner.map(CompactString::from),
            schedulable: true,
            ..Default::default()
        })
    };

    let buyer_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_afo_buyer_1"),
        owner_id: Some(CompactString::const_new("afo-buyer:u-live-1")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        tier_policy: Some(serde_json::json!({
            "category": "oauth",
            "group_type": "all",
            "permission_tier": "tenant",
            "owner_id": "afo-buyer:u-live-1",
        })),
        ..Default::default()
    };

    let afo_key_meta = serde_json::json!({
        "key_afo_buyer_1": {
            "role": "buyer",
            "afo_user_id": "u-live-1",
            "exclude_from_consumption": false,
            "format": null,
            "dynamic_afo_pool": true
        }
    });

    // Case 1: Supplier-owned AFO-tagged VM + untagged platform VM -> routes ONLY to supplier AFO VM.
    {
        let engine = build_engine(vec![
            (
                "vm-plat-untagged",
                Some(gateway_store::PLATFORM_OWNER_SENTINEL),
            ),
            ("vm-sup-afo", Some("sup-1")),
        ]);
        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "vm-plat-untagged".to_owned(),
            make_http_mock_vm("vm-plat-untagged", None),
        );
        fleet.vms.insert(
            "vm-sup-afo".to_owned(),
            make_http_mock_vm("vm-sup-afo", Some("sup-1")),
        );
        fleet.afo_runtime = Some(Arc::new(
            gateway_store::AfoRuntimeSnapshot::from_settings_values(
                Some(&serde_json::json!({ "mode": "afo" })),
                Some(&afo_key_meta),
                Some(&serde_json::json!({
                    "vm:vm-sup-afo": { "supplier_id": "sup-1", "external_source": "afo" }
                })),
                None,
                None,
            ),
        ));
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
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
            FailoverConfig::default(),
        );
        let uctx = UnifiedRequestContext {
            request_id: CompactString::const_new("req-afo-sup-1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
            api_key: buyer_key.clone(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        };
        let outcome = runner
            .execute_unified(uctx)
            .await
            .expect("AFO buyer should route onto AFO-tagged supplier VM");
        match outcome {
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_eq!(resp.status, StatusCode::OK);
                assert!(String::from_utf8_lossy(&resp.body).contains("afo-buyer-routed"));
            }
            other => panic!("expected Immediate 200 response, got {other:?}"),
        }
    }

    // Case 2: Explicitly AFO-tagged shared platform VM -> also admitted.
    {
        let engine = build_engine(vec![(
            "vm-plat-afo",
            Some(gateway_store::PLATFORM_OWNER_SENTINEL),
        )]);
        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "vm-plat-afo".to_owned(),
            make_http_mock_vm("vm-plat-afo", None),
        );
        fleet.afo_runtime = Some(Arc::new(
            gateway_store::AfoRuntimeSnapshot::from_settings_values(
                Some(&serde_json::json!({ "mode": "afo" })),
                Some(&afo_key_meta),
                Some(&serde_json::json!({
                    "vm:vm-plat-afo": { "supplier_id": "platform-self", "external_source": "afo" }
                })),
                None,
                None,
            ),
        ));
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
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
            FailoverConfig::default(),
        );
        let uctx = UnifiedRequestContext {
            request_id: CompactString::const_new("req-afo-plat-1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
            api_key: buyer_key.clone(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        };
        let outcome = runner
            .execute_unified(uctx)
            .await
            .expect("AFO buyer should route onto explicitly AFO-tagged platform VM");
        match outcome {
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_eq!(resp.status, StatusCode::OK);
                assert!(String::from_utf8_lossy(&resp.body).contains("afo-buyer-routed"));
            }
            other => panic!("expected Immediate 200 response, got {other:?}"),
        }
    }

    // Case 3: Only untagged platform/tenant VMs exist -> Fail-Closed (NEVER escapes!).
    {
        let engine = build_engine(vec![
            (
                "vm-plat-untagged",
                Some(gateway_store::PLATFORM_OWNER_SENTINEL),
            ),
            ("vm-other-tenant", Some("other-tenant")),
        ]);
        let mut fleet = MockFleetStore::default();
        fleet.vms.insert(
            "vm-plat-untagged".to_owned(),
            make_http_mock_vm("vm-plat-untagged", None),
        );
        fleet.vms.insert(
            "vm-other-tenant".to_owned(),
            make_http_mock_vm("vm-other-tenant", Some("other-tenant")),
        );
        fleet.afo_runtime = Some(Arc::new(
            gateway_store::AfoRuntimeSnapshot::from_settings_values(
                Some(&serde_json::json!({ "mode": "afo" })),
                Some(&afo_key_meta),
                Some(&serde_json::json!({})),
                None,
                None,
            ),
        ));
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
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
            FailoverConfig::default(),
        );
        let uctx = UnifiedRequestContext {
            request_id: CompactString::const_new("req-afo-failclosed"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":32,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
            api_key: buyer_key,
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        };
        let err = runner
            .execute_unified(uctx)
            .await
            .expect_err("AFO buyer must fail closed when zero AFO-tagged VMs exist");
        assert!(
            matches!(err, GatewayError::Schedule(_)),
            "expected Schedule rejection, got {err:?}"
        );
    }

    srv.await.unwrap();
}

#[tokio::test]
async fn afo_gemini_mock_enabled_delegates_gemini_requests_to_node_fallback() {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let fleet = MockFleetStore {
        afo_runtime: Some(Arc::new(
            gateway_store::AfoRuntimeSnapshot::from_settings_values(
                Some(&serde_json::json!({ "mode": "afo", "gemini_mock": true })),
                Some(&serde_json::json!({
                    "key_gem_buyer": { "role": "buyer", "afo_user_id": "u-gem" }
                })),
                Some(&serde_json::json!({
                    "gemini:gmock-1": { "supplier_id": "sup-1", "external_source": "afo" }
                })),
                None,
                None,
            ),
        )),
        ..Default::default()
    };
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::with_config(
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
        FailoverConfig::default(),
    );
    let buyer_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_gem_buyer"),
        owner_id: Some(CompactString::const_new("afo-buyer:u-gem")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        tier_policy: Some(serde_json::json!({
            "category": "oauth",
            "group_type": "gemini",
            "permission_tier": "tenant",
            "owner_id": "afo-buyer:u-gem",
        })),
        ..Default::default()
    };
    let uctx = UnifiedRequestContext {
        request_id: CompactString::const_new("req-afo-gmock"),
        endpoint_kind: InboundEndpointKind::Gemini {
            path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
        },
        method: "POST".to_owned(),
        path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(
            br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
        ),
        api_key: buyer_key,
        client_ip: None,
        device_id: None,
        enabled_platforms: EnabledTargetPlatforms::all(),
    };
    let outcome = runner
        .execute_unified(uctx)
        .await
        .expect("gemini_mock should fallback cleanly");
    assert!(
        matches!(outcome, UnifiedExecutionOutcome::FallbackToNode),
        "expected FallbackToNode when afo gemini_mock=true, got {outcome:?}"
    );
}
