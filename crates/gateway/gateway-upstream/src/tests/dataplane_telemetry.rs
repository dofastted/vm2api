use super::*;

pub(super) async fn lease_guard_drop_releases_lease_automatically() {
    let engine = sample_engine_with_claude_vm();
    let acquired = engine
        .acquire(AcquireRequest {
            request_id: CompactString::const_new("req-guard-1"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep-1"),
            min_config_version: 1,
            origin_pool_id: CompactString::const_new("__virtual_claude__"),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                api_key_id: CompactString::const_new("ak_test"),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                default_pool_id: Some(CompactString::const_new("__virtual_claude__")),
                ..Default::default()
            },
            model: CompactString::const_new("claude-sonnet-4-6"),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic.messages"),
            machine_id: None,
            session_id: CompactString::const_new("sess-1"),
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
        .expect("acquire should succeed");

    assert_eq!(engine.health().active_leases, 1);
    {
        let guard = LeaseGuard::new(Arc::clone(&engine), acquired.lease_id.clone());
        assert_eq!(guard.lease_id(), &acquired.lease_id);
    }
    assert_eq!(engine.health().active_leases, 0);
}

pub(super) fn passive_quota_headers_write_under_dataplane_source() {
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    let mut headers = HeaderMap::new();
    headers.insert(
        "anthropic-ratelimit-unified-5h-utilization",
        HeaderValue::from_static("0.72"),
    );
    headers.insert(
        "anthropic-ratelimit-unified-7d-utilization",
        HeaderValue::from_static("45"),
    );
    let future_reset_sec = (engine.now_ms() / 1000) + 3600;
    headers.insert(
        "anthropic-ratelimit-unified-5h-reset",
        HeaderValue::from_str(&future_reset_sec.to_string()).unwrap(),
    );

    let resp =
        apply_passive_quota_headers(&engine, CompactString::const_new("claude_vm:vm1"), &headers)
            .expect("should produce update");
    assert!(resp.ok);
    assert_eq!(resp.updated, 1);

    let live = engine.live_snapshot();
    let vm1 = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm1")
        .unwrap();
    assert!((vm1.quota_util_5h_pct - 72.0).abs() < 0.01);
    assert!((vm1.quota_util_7d_pct - 45.0).abs() < 0.01);
}

/// The official `/usage` probe admission bridge end to end: a persisted probe row whose
/// official window reads rejected/100% (e.g. an idle slot, or a `wrap` 429 whose kernel error
/// carries no passive `anthropic-ratelimit-unified-*` headers) must drive the engine's existing
/// quota gate through a `DataPlane` telemetry batch, and a later recovery probe must reopen the
/// node.
pub(super) fn official_probe_admission_gates_and_recovers() {
    use vm2_sched_helpers::dataplane::quota_oauth::official_quota_admission;

    // A dedicated engine whose node carries an account session key: the sample-cache
    // path (and its official-probe guard) only runs for nodes that have one, so the
    // shared fixture (key=None) would exercise nothing. Production shape has the key.
    let engine = {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let snap = ConfigSnapshot {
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
                weight_tier: 1,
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
                account_session_key: Some(CompactString::const_new("claude_vm:vm1")),
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
                codex_trust_theta: None,
                codex_plan_kappa: None,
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
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-official-e2e"),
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
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let future_reset_ms = engine.now_ms() + 3_600_000;
    let future_reset_iso = {
        let mut buf = String::new();
        let secs = future_reset_ms / 1000;
        // RFC 3339 via the shared helper for readability of the failure diff.
        let _ = secs;
        let iso = vm2_sched_helpers::dataplane::window::iso(future_reset_ms as f64);
        iso.clone_into(&mut buf);
        buf
    };

    // 1. Blocked: probe says rejected/100% with a future reset, header sample is older.
    let unified = serde_json::json!({
        "official": { "5h": { "utilization": 1.0, "reset": future_reset_iso, "status": "rejected" } },
        "headers": { "5h": { "utilization": 0.30, "reset": future_reset_iso, "status": "allowed" } },
        "quota_observed_at": {
            "official": { "5h": future_reset_iso },
            "headers": { "5h": "2020-01-01T00:00:00.000Z" },
        },
    });
    let facts =
        official_quota_admission(Some(&unified), engine.now_ms()).expect("probe must block");
    let source = TelemetrySource::DataPlane;
    engine.update_telemetry_from(
        source,
        TelemetryBatchRequest {
            source,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                quota_util_5h_pct: facts.util_5h_pct,
                quota_util_7d_pct: facts.util_7d_pct,
                quota_reset_5h_at_ms: facts.reset_5h_at_ms.map(Some),
                quota_reset_7d_at_ms: facts.reset_7d_at_ms.map(Some),
                quota_official_probe: Some(true),
                ..Default::default()
            }],
        },
    );

    let live = engine.live_snapshot();
    let vm1 = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm1")
        .unwrap();
    assert!(
        (vm1.quota_util_5h_pct - 100.0).abs() < 0.01,
        "probe 100% installed"
    );
    // The official reading must stay out of the passive sample cache: a probe sample
    // merged back into `unified.headers` would look newer than the probe itself and
    // suppress every later probe for that window.
    assert!(
        engine
            .node_quota_samples("claude_vm:vm1", "claude_vm:vm1")
            .iter()
            .all(Option::is_none),
        "official probe must not enter the passive quota sample cache"
    );
    assert!(vm1.restricted, "quota gate must restrict the node");
    assert!(
        vm1.restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
        "gate reason must be QuotaGateReached, got {:?}",
        vm1.restrict_reasons
    );

    // 2. Recovery: a later probe reads the window healthy again at 30%.
    let recovered = serde_json::json!({
        "official": { "5h": { "utilization": 0.30, "reset": future_reset_iso, "status": "allowed" } },
        "headers": { "5h": { "utilization": 0.30, "reset": future_reset_iso, "status": "allowed" } },
        "quota_observed_at": {
            "official": { "5h": future_reset_iso },
            "headers": { "5h": "2020-01-01T00:00:00.000Z" },
        },
    });
    let facts = official_quota_admission(Some(&recovered), engine.now_ms())
        .expect("recovery probe must push the fresh reading");
    engine.update_telemetry_from(
        source,
        TelemetryBatchRequest {
            source,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                quota_util_5h_pct: facts.util_5h_pct,
                quota_util_7d_pct: facts.util_7d_pct,
                quota_official_probe: Some(true),
                ..Default::default()
            }],
        },
    );
    let live = engine.live_snapshot();
    let vm1 = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm1")
        .unwrap();
    assert!(
        (vm1.quota_util_5h_pct - 30.0).abs() < 0.01,
        "recovery installed"
    );
    assert!(!vm1.restricted, "gate must reopen");
}

pub(super) fn passive_auth_dead_401_locks_node_against_control_plane_overwrite() {
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    let headers = HeaderMap::new();
    let resp = apply_upstream_response_telemetry(
        &engine,
        CompactString::const_new("claude_vm:vm1"),
        StatusCode::UNAUTHORIZED,
        &headers,
        Some(r#"{"error":{"type":"authentication_error","message":"invalid_grant"}}"#),
    )
    .expect("401 auth_dead should emit dataplane telemetry");
    assert_eq!(resp.updated, 1);

    // ControlPlane push attempting to flip schedulable=true must be ignored.
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                schedulable: Some(true),
                quota_util_5h_pct: Some(5.0),
                ..Default::default()
            }],
        },
    );

    let live = engine.live_snapshot();
    let vm1 = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm1")
        .unwrap();
    assert!(!vm1.schedulable);
    assert_eq!(vm1.unschedulable_reason.as_deref(), Some("auth_dead"));
}

fn push_control_plane(engine: &SchedulerEngine, schedulable: bool, reason: Option<&'static str>) {
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                schedulable: Some(schedulable),
                unschedulable_reason: Some(reason.map(CompactString::const_new)),
                ..Default::default()
            }],
        },
    );
}

fn vm1_state(engine: &SchedulerEngine) -> (bool, Option<String>) {
    let live = engine.live_snapshot();
    let vm1 = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm1")
        .unwrap();
    (
        vm1.schedulable,
        vm1.unschedulable_reason.as_deref().map(str::to_owned),
    )
}

pub(super) fn control_plane_credential_gate_is_lifted_by_control_plane_after_oauth_import() {
    // New slot: Node gate reports `no_credential` before the OAuth import, then
    // `schedulable=true` once the credential lands. The reason text contains
    // "credential" but it is the control plane's own verdict, not a dataplane lock.
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    push_control_plane(&engine, false, Some("no_credential"));
    assert_eq!(
        vm1_state(&engine),
        (false, Some("no_credential".to_owned()))
    );

    push_control_plane(&engine, true, None);
    assert_eq!(vm1_state(&engine), (true, None));
}

pub(super) fn bootstrap_hydrated_no_credential_is_lifted_by_control_plane_after_oauth_import() {
    // A scheduler restart between slot creation and the OAuth import replays Node's `initial_telemetry`.
    // That payload is the control plane's own verdict, so the hydrated `no_credential` must be liftable.
    let engine = sample_engine_with_claude_vm_and_telemetry(vec![NodeTelemetryUpdate {
        node_key: CompactString::const_new("claude_vm:vm1"),
        schedulable: Some(false),
        unschedulable_reason: Some(Some(CompactString::const_new("no_credential"))),
        ..Default::default()
    }]);
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    assert_eq!(
        vm1_state(&engine),
        (false, Some("no_credential".to_owned()))
    );

    push_control_plane(&engine, true, None);
    assert_eq!(vm1_state(&engine), (true, None));
}

pub(super) fn dataplane_auth_dead_after_control_plane_gate_still_locks() {
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);

    push_control_plane(&engine, false, Some("no_credential"));
    let headers = HeaderMap::new();
    apply_upstream_response_telemetry(
        &engine,
        CompactString::const_new("claude_vm:vm1"),
        StatusCode::UNAUTHORIZED,
        &headers,
        Some(r#"{"error":{"type":"authentication_error","message":"invalid_grant"}}"#),
    )
    .expect("401 auth_dead should emit dataplane telemetry");

    push_control_plane(&engine, true, None);
    let (schedulable, reason) = vm1_state(&engine);
    assert!(!schedulable);
    assert_eq!(reason.as_deref(), Some("auth_dead"));
}

pub(super) fn rebootstrap_replay_does_not_lift_a_dataplane_auth_dead_lock() {
    // The data plane locked the node (401 `auth_dead`). A later re-bootstrap replays Node's telemetry, which can
    // carry a different reason (or none); the lock field alone must keep the control plane from lifting it.
    for replayed in [
        Some(Some(CompactString::const_new("no_credential"))),
        Some(None),
    ] {
        let engine = sample_engine_with_claude_vm();
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        let headers = HeaderMap::new();
        apply_upstream_response_telemetry(
            &engine,
            CompactString::const_new("claude_vm:vm1"),
            StatusCode::UNAUTHORIZED,
            &headers,
            Some(r#"{"error":{"type":"authentication_error","message":"invalid_grant"}}"#),
        )
        .expect("401 auth_dead should emit dataplane telemetry");
        assert_eq!(vm1_state(&engine), (false, Some("auth_dead".to_owned())));

        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-3"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: engine.config_snapshot().raw.clone(),
            initial_telemetry: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                schedulable: Some(false),
                unschedulable_reason: Some(replayed.clone().flatten())
                    .filter(|_| replayed.is_some()),
                ..Default::default()
            }],
            ..Default::default()
        });
        push_control_plane(&engine, true, None);
        let (schedulable, _) = vm1_state(&engine);
        assert!(
            !schedulable,
            "replayed reason {replayed:?} must not unlock a dataplane auth_dead lock"
        );
    }
}

pub(super) fn google_403_auth_dead_and_permanent_ban_bodies_lock_dataplane_and_classify_correctly()
{
    use scheduler_proto::ErrorClass;

    let headers = HeaderMap::new();
    let now = 1_750_000_000_000u64;

    // 1. VALIDATION_REQUIRED 403 -> auth_dead + AuthError
    let verify_cls = classify_upstream_http_response(
        StatusCode::FORBIDDEN,
        &headers,
        Some(
            r#"{"error":{"code":403,"message":"VALIDATION_REQUIRED","status":"PERMISSION_DENIED"}}"#,
        ),
        now,
    );
    assert!(verify_cls.auth_dead);
    assert_eq!(verify_cls.error_class, ErrorClass::AuthError);

    // 2. TOS_VIOLATION / ACCOUNT_SUSPENDED / gemini_account_ineligible / plain-text TOS 403 -> auth_dead + PermanentBan
    for body in [
        r#"{"error":{"reason":"TOS_VIOLATION","message":"Account disabled"}}"#,
        r#"{"error":{"code":"gemini_account_ineligible","reason":"ACCOUNT_SUSPENDED"}}"#,
        r#"{"code":"account_tos_disabled"}"#,
        r#"{"error":{"code":403,"message":"This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.","status":"PERMISSION_DENIED"}}"#,
        r#"{"error":{"message":"该账号因违反服务条款已停用"}}"#,
        r#"{"error":{"message":"This account has been suspended"}}"#,
    ] {
        let cls = classify_upstream_http_response(StatusCode::FORBIDDEN, &headers, Some(body), now);
        assert!(cls.auth_dead, "body should trigger auth_dead: {body}");
        assert_eq!(
            cls.error_class,
            ErrorClass::PermanentBan,
            "confirmed ban body must classify as PermanentBan: {body}"
        );
    }

    // 3. Proxy edge HTML 403 must NOT falsely lock credentials
    let edge_cls = classify_upstream_http_response(
        StatusCode::FORBIDDEN,
        &headers,
        Some("<!doctype html><html>Cloudflare Just a moment</html>"),
        now,
    );
    assert!(!edge_cls.auth_dead);

    // 4. apply_upstream_response_telemetry locks GeminiEnv against ControlPlane overwrite
    let engine = SchedulerEngine::new(EngineOptions::default());
    let g1 = BackendNodeConfig {
        node_key: CompactString::const_new("gemini_env:g1"),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::const_new("g1"),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("google")),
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
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gem"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![g1],
            pools: vec![],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

    let resp = apply_upstream_response_telemetry(
        &engine,
        CompactString::const_new("gemini_env:g1"),
        StatusCode::FORBIDDEN,
        &headers,
        Some(r#"{"error":{"reason":"TOS_VIOLATION"}}"#),
    )
    .expect("Google 403 TOS_VIOLATION must emit dataplane auth_dead telemetry");
    assert_eq!(resp.updated, 1);

    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g1"),
                schedulable: Some(true),
                ..Default::default()
            }],
        },
    );
    let live = engine.live_snapshot();
    let node = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "gemini_env:g1")
        .unwrap();
    assert!(!node.schedulable);
    assert_eq!(node.unschedulable_reason.as_deref(), Some("auth_dead"));
}

pub(super) fn passive_signals_parse_rfc3339_reset_retry_after_and_overloaded() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "anthropic-ratelimit-unified-5h-reset",
        HeaderValue::from_static("2026-12-06T12:00:00Z"),
    );
    headers.insert(
        "anthropic-ratelimit-unified-7d_oi-utilization",
        HeaderValue::from_static("0.91"),
    );
    headers.insert("retry-after", HeaderValue::from_static("45"));

    let now_ms = 1_796_550_000_000;
    let signals = parse_passive_upstream_signals(
        StatusCode::from_u16(529).unwrap(),
        &headers,
        Some(r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
        now_ms,
    );
    assert!(signals.overloaded);
    assert_eq!(signals.retry_after_sec, Some(45));
    assert!((signals.quota_fable_util_7d_pct.unwrap() - 91.0).abs() < 0.01);
    assert!(signals.quota.quota_reset_5h_at_ms.unwrap() > 1_796_500_000_000);

    let formatted = error::format_utc_rfc3339_ms(signals.quota.quota_reset_5h_at_ms.unwrap());
    assert_eq!(formatted, "2026-12-06T12:00:00.000Z");

    let class = classify_upstream_http_response(
        StatusCode::from_u16(529).unwrap(),
        &headers,
        Some(r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
        now_ms,
    );
    assert_eq!(
        class.error_class,
        scheduler_proto::ErrorClass::Overloaded529
    );
    assert!(class.retryable);
    assert!(class.retry_same_account);

    let empty_headers = HeaderMap::new();
    let uninit = classify_upstream_http_response(
        StatusCode::BAD_GATEWAY,
        &empty_headers,
        Some(
            r#"{"error":{"code":"acp_models_uninitialized","message":"ACP session/new returned without initialized availableModels catalog"}}"#,
        ),
        now_ms,
    );
    assert_eq!(uninit.error_class, scheduler_proto::ErrorClass::Server5xx);
    assert!(uninit.retryable);
    assert!(!uninit.retry_same_account);
    assert!(!uninit.auth_dead);
    assert_eq!(uninit.reason.as_str(), "acp_models_uninitialized");

    let draining = classify_upstream_http_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &empty_headers,
        Some(r#"{"error":{"code":"acp_worker_draining","message":"worker draining"}}"#),
        now_ms,
    );
    assert_eq!(draining.error_class, scheduler_proto::ErrorClass::Server5xx);
    assert!(draining.retryable);
    assert!(draining.retry_same_account);
    assert_eq!(draining.reason.as_str(), "acp_worker_draining");

    let auth_surfaced = classify_upstream_http_response(
        StatusCode::FORBIDDEN,
        &empty_headers,
        Some(r#"{"error":{"code":"account_reauth_required","message":"403 Forbidden"}}"#),
        now_ms,
    );
    assert_eq!(
        auth_surfaced.error_class,
        scheduler_proto::ErrorClass::AuthError
    );
    assert!(auth_surfaced.retryable);
    assert!(!auth_surfaced.retry_same_account);
    assert!(auth_surfaced.auth_dead);
}

pub(super) fn classify_upstream_503_runtime_queue_full_returns_kernel_busy_without_same_account_retry()
 {
    let headers = HeaderMap::new();
    let now_ms = 1_796_500_000_000;

    for body in [
        r#"{"type":"error","error":{"code":"slot_busy","type":"overloaded_error","message":"runtime queue is full"}}"#,
        r#"{"type":"error","error":{"code":"runtime_queue_full","message":"Slot runtime request queue is full"}}"#,
    ] {
        let class = classify_upstream_http_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &headers,
            Some(body),
            now_ms,
        );
        assert_eq!(class.error_class, scheduler_proto::ErrorClass::KernelBusy);
        assert_eq!(class.reason.as_str(), "runtime_queue_full");
        assert!(class.retryable);
        assert!(
            !class.retry_same_account,
            "saturated kernel queue must switch nodes rather than retry the same full kernel"
        );
    }

    // Generic 503 overloaded_error and generic 503 5xx preserve their existing classifications
    let overloaded = classify_upstream_http_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &headers,
        Some(r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#),
        now_ms,
    );
    assert_eq!(
        overloaded.error_class,
        scheduler_proto::ErrorClass::Overloaded529
    );
    assert!(overloaded.retry_same_account);

    let generic_503 = classify_upstream_http_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &headers,
        Some(r#"{"error":{"message":"internal gateway failure"}}"#),
        now_ms,
    );
    assert_eq!(
        generic_503.error_class,
        scheduler_proto::ErrorClass::Server5xx
    );
    assert!(generic_503.retry_same_account);
}

pub(super) fn classify_upstream_403_edge_keywords_and_empty_body_do_not_mark_auth_dead() {
    let headers = HeaderMap::new();
    let now_ms = 1_796_500_000;

    for body in [
        "upstream proxy denied access",
        "Please solve the captcha to continue",
        "Cloudflare turnstile widget failed",
        "script src=\"/cdn-cgi/challenge-platform/h/g/orchestrate\"",
    ] {
        let sig =
            parse_passive_upstream_signals(StatusCode::FORBIDDEN, &headers, Some(body), now_ms);
        assert!(!sig.auth_dead, "edge 403 must not set auth_dead: {body}");
        let class =
            classify_upstream_http_response(StatusCode::FORBIDDEN, &headers, Some(body), now_ms);
        assert_eq!(
            class.error_class,
            scheduler_proto::ErrorClass::Transport,
            "edge 403 must map to Transport: {body}"
        );
        assert!(
            !class.auth_dead,
            "edge 403 class must not set auth_dead: {body}"
        );
        assert_eq!(class.reason.as_str(), "proxy_edge_403");
    }

    for empty in [None, Some(""), Some("   \r\n\t ")] {
        let sig = parse_passive_upstream_signals(StatusCode::FORBIDDEN, &headers, empty, now_ms);
        assert!(!sig.auth_dead, "empty 403 must not lock schedulable=false");
        let class = classify_upstream_http_response(StatusCode::FORBIDDEN, &headers, empty, now_ms);
        assert!(
            !class.auth_dead,
            "empty 403 classification must not set auth_dead"
        );
        assert_eq!(class.error_class, scheduler_proto::ErrorClass::AuthError);
    }

    let real_auth = parse_passive_upstream_signals(
        StatusCode::FORBIDDEN,
        &headers,
        Some(r#"{"type":"error","error":{"type":"permission_error","message":"denied"}}"#),
        now_ms,
    );
    assert!(real_auth.auth_dead);
}

/// A 401 from an attempt that began before the slot's latest OAuth rotation reports the access
/// token that rotation replaced (#4740): the node must stay schedulable. The same 401 from an
/// attempt that began at the rotation carries the current credential and still locks.
pub(super) fn stale_attempt_401_does_not_lock_while_current_attempt_401_does() {
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let key = CompactString::const_new("claude_vm:vm1");
    let body = Some(
        r#"{"error":{"type":"authentication_error","message":"OAuth access token has been revoked."}}"#,
    );
    let rotated_at_ms = engine.now_ms();

    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: key.clone(),
                credential_rotated_at_ms: Some(rotated_at_ms),
                ..Default::default()
            }],
        },
    );

    apply_upstream_attempt_response_telemetry(
        &engine,
        key.clone(),
        StatusCode::UNAUTHORIZED,
        &HeaderMap::new(),
        body,
        rotated_at_ms - 1,
    );
    assert_eq!(vm1_state(&engine), (true, None));

    apply_upstream_attempt_response_telemetry(
        &engine,
        key.clone(),
        StatusCode::UNAUTHORIZED,
        &HeaderMap::new(),
        body,
        rotated_at_ms,
    );
    assert_eq!(vm1_state(&engine), (false, Some("auth_dead".to_owned())));
}
