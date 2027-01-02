use super::*;
mod seats;
use compact_str::CompactString;
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, BootstrapRequest, ConfigSnapshot, DrainRequest,
    ErrorClass, MainPoolKind, MemberRole, ModelFamily, NodeCapacityConfig, NodeKey, NodePenaltyDto,
    NodeTelemetryUpdate, NodeType, PoolConfig, PoolId, PoolMemberConfig, Provider, ProviderScope,
    ReleaseOutcome, ReleaseRequest, Role, ScheduleError, StickyBindingDto, StickyQuery,
    StickyScopeKind, SystemPromptMode, TelemetryBatchRequest, TelemetrySource, UnrestRequest,
    WeightTierMode,
};

fn minimal_acquire_req(pool_id: &str, model: &str) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::const_new("req-db-hydrate-1"),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep-1"),
        min_config_version: 0,
        origin_pool_id: PoolId::from(pool_id),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("ak_test"),
            pool_binding_mode: scheduler_proto::PoolBindingMode::LegacyScope,
            allowed_pool_ids: vec![PoolId::from(pool_id)],
            ..Default::default()
        },
        model: CompactString::from(model),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
        machine_id: None,
        session_id: CompactString::const_new("sess-1"),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: None,
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: true,
        is_admin_diagnostic: false,
        pin_node_key: None,
        exclude_nodes: Vec::new(),
        keep_pin_on_model_gate: false,
        model_gated_node_keys: Vec::new(),
        skip_session_gate: false,
        session_affinity_first: true,
        continuing_node_keys: Vec::new(),
        quota_group: None,
        is_large_cold: false,
        estimated_uncached_tokens: None,
        is_fable_model: false,
        model_group: None,
        bypass_model_group_quota: false,
        ..Default::default()
    }
}

fn gemini_test_engine() -> (SchedulerEngine, Arc<crate::ManualClock>, NodeKey) {
    let clock = Arc::new(crate::ManualClock::new(1_790_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let key = NodeKey::from("gemini_env:g1");
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: serde_json::from_value(serde_json::json!({
            "gemini_turn_bindings":{"gemini_env:g1":{"resources":[],"api_key":false}},
            "pools": [{
                "id": "google", "provider_scope": "google", "main_pool": "google",
                "members": [{"node_key": key, "node_type": "gemini_env", "node_id": "g1"}]
            }],
            "nodes": [{"node_key": key, "node_type": "gemini_env", "node_id": "g1", "provider": "google"}]
        })).unwrap(),
        ..Default::default()
    });
    (engine, clock, key)
}

#[test]
fn gemini_quota_retest_only_reconciles_the_tested_model_and_group() {
    use crate::node_state::ModelCooldownEntry;

    let (engine, clock, key) = gemini_test_engine();
    let model = "gemini-4-neon";
    let image = "gemini-nano-banana-3";
    let node = engine.nodes.get(&key).unwrap().clone();
    let original = engine.now_ms() + 200_000_000;
    {
        let mut st = node.inner.lock();
        let quota = ModelCooldownEntry {
            until_ms: original,
            reason: "quota_exhausted".into(),
            ladder_step: 2,
        };
        for scope in [
            model,
            image,
            "group:gemini",
            "group:3p",
            "group:gemini-argon-wtu",
        ] {
            st.model_cooldowns.insert(scope.into(), quota.clone());
        }
        for group in ["gemini", "3p"] {
            st.model_group_cooldowns.insert(group.into(), quota.clone());
        }
        st.sync_fast(&node.fast);
    }
    let test = |status, retry| scheduler_proto::HealthObserveRequest {
        node_key: key.clone(),
        source: "model_test".into(),
        raw_json: Some(serde_json::json!({"model":model})),
        quota_scope_kind: Some("quota_group".into()),
        quota_scope_id: Some("gemini".into()),
        http_status: Some(status),
        retry_at_ms: retry,
        ..Default::default()
    };
    let mut stale = test(200, None);
    stale.raw_json = Some(serde_json::json!({"model":model,"credential_generation":"old"}));
    assert!(!engine.observe_health(stale).ok);
    for status in [503, 429] {
        clock.advance_ms(1);
        engine.observe_health(test(status, None));
        assert_eq!(
            engine.model_cooldown_until_ms(&key, "group:gemini"),
            original
        );
    }
    for retry in [original + 10_000, original - 10_000] {
        clock.advance_ms(1);
        assert!(engine.observe_health(test(429, Some(retry))).ok);
        assert_eq!(engine.model_cooldown_until_ms(&key, "group:gemini"), retry);
        assert_eq!(
            node.inner.lock().model_group_cooldowns["gemini"].until_ms,
            retry
        );
        let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
        assert!(batch.penalty_deletes.is_empty());
        assert!(
            batch
                .penalty_upserts
                .iter()
                .any(|p| p.model_scope == "group:gemini" && p.cooldown_until_ms == retry)
        );
        engine
            .drain_persistence(DrainRequest {
                ack_batch_id: batch.batch_id,
                ack_only: true,
                ..Default::default()
            })
            .unwrap();
    }
    clock.advance_ms(1);
    assert!(engine.observe_health(test(200, None)).ok);
    assert_eq!(
        engine.attempt_cooldown_until(&key, model, None, Some("gemini")),
        None
    );
    for scope in [image, "group:3p", "group:gemini-argon-wtu"] {
        assert_eq!(engine.model_cooldown_until_ms(&key, scope), original);
    }
    assert_eq!(
        node.inner.lock().model_group_cooldowns["3p"].until_ms,
        original
    );
    let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
    let mut deleted: Vec<_> = batch
        .penalty_deletes
        .iter()
        .map(|p| p.model_scope.as_str())
        .collect();
    deleted.sort_unstable();
    assert_eq!(deleted, [model, "group:gemini"]);
}

fn gemini_quota_test_requests(
    key: &NodeKey,
) -> (scheduler_proto::HealthObserveRequest, AcquireRequest) {
    let success = scheduler_proto::HealthObserveRequest {
        node_key: key.clone(),
        source: "model_test".into(),
        http_status: Some(200),
        raw_json: Some(serde_json::json!({"model":"gemini-4-neon"})),
        quota_scope_kind: Some("quota_group".into()),
        quota_scope_id: Some("gemini".into()),
        ..Default::default()
    };
    let mut req = minimal_acquire_req("google", "gemini-4-neon");
    req.protocol = "gemini".into();
    req.model_family = ModelFamily::Gemini;
    req.quota_group = Some("gemini".into());
    (success, req)
}

#[tokio::test]
async fn gemini_quota_retest_recovers_upstream_validation_without_clearing_image() {
    let (engine, clock, key) = gemini_test_engine();
    let (success, mut req) = gemini_quota_test_requests(&key);
    engine.observe_health(success.clone());
    let image = "gemini-nano-banana-3";
    for (model, signature) in [
        (image, Some("gemini_model_quota_exhausted")),
        ("gemini-2.5-pro", None),
    ] {
        let lease = engine
            .acquire(AcquireRequest {
                model: model.into(),
                request_id: model.into(),
                ..req.clone()
            })
            .await
            .unwrap();
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(429),
            error_class: Some(scheduler_proto::ErrorClass::QuotaExhausted),
            error_signature: signature.map(str::to_owned),
            retry_after_sec: Some(200_000),
            ..Default::default()
        });
    }
    let until = engine.now_ms() + 200_000_000;
    assert_eq!(engine.model_cooldown_until_ms(&key, image), until);
    assert_eq!(engine.model_cooldown_until_ms(&key, "group:gemini"), until);
    clock.advance_ms(1);
    let response = engine.observe_health(scheduler_proto::HealthObserveRequest {
        http_status: Some(403),
        upstream_reason: Some("VALIDATION_REQUIRED".into()),
        error_code: Some("gemini_account_verification_required".into()),
        ..success.clone()
    });
    assert!(response.accepted > 0);
    assert_eq!(
        engine.live_snapshot().nodes[0]
            .unschedulable_reason
            .as_deref(),
        Some("VALIDATION_REQUIRED")
    );
    clock.advance_ms(1);
    engine.begin_gemini_model_test(&key, &req.model, Some("gemini"));
    assert!(engine.observe_health(success).ok);
    assert!(engine.live_snapshot().nodes[0].schedulable);
    assert_eq!(engine.model_cooldown_until_ms(&key, image), until);
    assert_eq!(engine.model_cooldown_until_ms(&key, "group:gemini"), 0);
    req.request_id = "recovered".into();
    assert_eq!(
        engine.acquire(req).await.unwrap().selected_node.node_key,
        key
    );
}

#[tokio::test]
async fn gemini_quota_retest_concurrent_429_fences_only_the_inflight_result() {
    check_gemini_concurrent_quota(200, None).await;
}

#[tokio::test]
async fn gemini_quota_retest_concurrent_429_cannot_shorten_new_limit() {
    for retry in [90_000, 7_200_000] {
        check_gemini_concurrent_quota(429, Some(retry)).await;
    }
}

async fn check_gemini_concurrent_quota(status: u16, retry: Option<u64>) {
    let (engine, clock, key) = gemini_test_engine();
    let (success, req) = gemini_quota_test_requests(&key);
    engine.observe_health(success.clone());
    let first = engine.acquire(req.clone()).await.unwrap();
    engine.begin_gemini_model_test(&key, &req.model, Some("gemini"));
    engine.release(ReleaseRequest {
        lease_id: first.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(scheduler_proto::ErrorClass::QuotaExhausted),
        retry_after_sec: Some(3600),
        ..Default::default()
    });
    let expected = clock.current_ms() + 3_600_000;
    clock.advance_ms(1);
    let response = engine.observe_health(scheduler_proto::HealthObserveRequest {
        http_status: Some(status),
        retry_at_ms: retry.map(|ms| clock.current_ms() + ms),
        ..success.clone()
    });
    let expected = expected.max(retry.map_or(0, |ms| clock.current_ms() + ms));
    assert_eq!(
        engine.model_cooldown_until_ms(&key, "group:gemini"),
        expected
    );
    let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
    assert_eq!(batch.penalty_upserts[0].cooldown_until_ms, expected);
    assert!(batch.penalty_deletes.is_empty());
    if status == 200 {
        assert!(!response.ok);
        assert!(engine.gemini_recheck_model(&key).is_some());
    } else {
        assert_eq!(
            engine.live_snapshot().nodes[0]
                .health_verdict
                .as_ref()
                .unwrap()["gemini"]["next_probe_at_ms"],
            expected
        );
    }
    clock.advance_ms(1);
    assert!(engine.observe_health(success).ok);
    assert_eq!(engine.model_cooldown_until_ms(&key, "group:gemini"), 0);
}

#[tokio::test]
async fn gemini_quota_retest_preserves_operator_and_credential_blocks() {
    for reason in [
        "manual_off",
        "verification_required",
        "account_banned",
        "invalid_grant",
    ] {
        let (engine, clock, key) = gemini_test_engine();
        let (success, mut req) = gemini_quota_test_requests(&key);
        engine.observe_health(success.clone());
        let first = engine.acquire(req.clone()).await.unwrap();
        engine.release(ReleaseRequest {
            lease_id: first.lease_id,
            http_status: Some(429),
            error_class: Some(scheduler_proto::ErrorClass::QuotaExhausted),
            retry_after_sec: Some(3600),
            outcome: ReleaseOutcome::Error,
            ..Default::default()
        });
        clock.advance_ms(1);
        match reason {
            "invalid_grant" => {
                engine.observe_health(scheduler_proto::HealthObserveRequest {
                    node_key: key.clone(),
                    source: "refresh".into(),
                    error_code: Some(reason.into()),
                    ..Default::default()
                });
            }
            "account_banned" => {
                let node = engine.nodes.get(&key).unwrap();
                let mut st = node.inner.lock();
                st.permanent_unschedulable = true;
                st.permanent_reason = Some(reason.into());
                st.sync_fast(&node.fast);
            }
            _ => {
                engine.update_telemetry_from(
                    TelemetrySource::ControlPlane,
                    TelemetryBatchRequest {
                        source: TelemetrySource::ControlPlane,
                        nodes: vec![NodeTelemetryUpdate {
                            node_key: key.clone(),
                            schedulable: Some(false),
                            unschedulable_reason: Some(Some(reason.into())),
                            ..Default::default()
                        }],
                    },
                );
            }
        }
        let before = engine.live_snapshot().nodes.remove(0);
        assert!(
            !before.schedulable || before.permanent_unschedulable,
            "{reason}"
        );
        clock.advance_ms(1);
        engine.observe_health(success.clone());
        let after = engine.live_snapshot().nodes.remove(0);
        assert_eq!(
            before.unschedulable_reason, after.unschedulable_reason,
            "{reason}"
        );
        assert_eq!(
            before.permanent_unschedulable, after.permanent_unschedulable,
            "{reason}"
        );
        req.request_id = "after".into();
        assert!(engine.acquire(req.clone()).await.is_err(), "{reason}");
        assert!(engine.model_cooldown_until_ms(&key, "group:gemini") > engine.now_ms());
        clock.advance_ms(3_600_000);
        engine.observe_health(success);
        req.request_id = "expired".into();
        assert!(engine.acquire(req).await.is_err(), "{reason}");
    }
}

#[tokio::test]
async fn gemini_requires_model_test_and_business_errors_do_not_replace_it() {
    let (engine, _, key) = gemini_test_engine();
    let mut req = minimal_acquire_req("google", "gemini-2.5-pro");
    req.model_family = ModelFamily::Gemini;
    req.protocol = "gemini".into();
    assert!(engine.acquire(req.clone()).await.is_err());
    let mut diagnostic = req.clone();
    diagnostic.is_admin_diagnostic = true;
    diagnostic.pin_node_key = Some(key.clone());
    diagnostic.request_id = "diagnostic".into();
    let lease = engine.acquire(diagnostic).await.unwrap();
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert!(!engine.is_node_effectively_schedulable(&key));
    engine.observe_health(scheduler_proto::HealthObserveRequest {
        node_key: key.clone(),
        source: "model_test".into(),
        http_status: Some(200),
        ..Default::default()
    });
    assert!(engine.is_node_effectively_schedulable(&key));
    req.request_id = "business".into();
    let lease = engine.acquire(req).await.unwrap();
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(400),
        ..Default::default()
    });
    assert!(engine.is_node_effectively_schedulable(&key));
}

#[tokio::test]
async fn hydrate_topology_from_db_enables_acquire_and_yields_to_control_plane_bootstrap() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    assert!(!engine.health().bootstrapped);
    assert!(!engine.is_control_plane_bootstrapped());

    let node_key = NodeKey::from("claude_vm:vm-db-1");
    let db_snap = ConfigSnapshot {
        config_version: 99, // hydrate_topology_from_db must pin to 0 before Node push
        pools: vec![PoolConfig {
            id: PoolId::from("__virtual_claude__"),
            slug: CompactString::const_new("__virtual_claude__"),
            name: CompactString::const_new("Virtual Legacy Claude"),
            provider_scope: ProviderScope::Anthropic,
            main_pool: Some(MainPoolKind::Anthropic),
            system_prompt_mode: SystemPromptMode::InheritGlobal,
            members: vec![PoolMemberConfig {
                node_key: node_key.clone(),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-db-1"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            }],
            ..Default::default()
        }],
        nodes: vec![BackendNodeConfig {
            node_key: node_key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm-db-1"),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: Some(CompactString::const_new("__platform__")),
            plan_tier: Some(CompactString::const_new("max")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: Vec::new(),
            capacity: NodeCapacityConfig::default(),
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        }],
        ..Default::default()
    };

    assert!(engine.hydrate_topology_from_db(db_snap.clone()));
    assert!(engine.health().bootstrapped);
    assert_eq!(engine.health().config_version, 0);
    assert!(!engine.is_control_plane_bootstrapped());

    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: node_key.clone(),
                schedulable: Some(true),
                proxy_ready: Some(true),
                ..Default::default()
            }],
        },
    );
    let acq = engine
        .acquire(minimal_acquire_req(
            "__virtual_claude__",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("DB-hydrated topology must serve acquire before Node bootstrap");
    assert_eq!(acq.selected_node.node_key, node_key);
    let _ = engine.release(ReleaseRequest {
        lease_id: acq.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });

    let cp_snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: PoolId::from("pool_cp_only"),
            slug: CompactString::const_new("pool_cp_only"),
            name: CompactString::const_new("Control Plane Pool"),
            provider_scope: ProviderScope::Anthropic,
            main_pool: Some(MainPoolKind::Anthropic),
            members: Vec::new(),
            ..Default::default()
        }],
        nodes: Vec::new(),
        ..Default::default()
    };
    let boot = engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-cp"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: cp_snap,
        ..Default::default()
    });
    assert!(boot.bootstrapped);
    assert_eq!(boot.config_version, 1);
    assert!(engine.is_control_plane_bootstrapped());
    assert!(
        !engine.hydrate_topology_from_db(db_snap),
        "hydrate_topology_from_db must become no-op once control-plane bootstrap landed"
    );
    assert_eq!(engine.health().config_version, 1);
}

#[tokio::test]
async fn set_role_gates_persistence_drain_and_admin_mutations_wake_flusher() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    assert_eq!(engine.role(), Role::Leader);

    assert_eq!(engine.set_role(Role::Standby), Role::Leader);
    assert_eq!(engine.role(), Role::Standby);
    assert!(matches!(
        engine.drain_persistence(DrainRequest {
            max_items: 16,
            ack_batch_id: None,
            ack_only: false,
        }),
        Err(ScheduleError::StandbyDrainForbidden)
    ));

    assert_eq!(engine.set_role(Role::Leader), Role::Standby);
    assert!(
        engine
            .drain_persistence(DrainRequest {
                max_items: 16,
                ack_batch_id: None,
                ack_only: false,
            })
            .is_ok()
    );

    let now = engine.now_ms();
    let node_key = NodeKey::from("claude_vm:vm-wake");
    engine.hydrate_persisted_state(
        &[StickyBindingDto {
            scope_kind: StickyScopeKind::Session,
            pool_id: PoolId::from("pool_wake"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::const_new("sess-wake"),
            node_key: node_key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm-wake"),
            machine_id: None,
            generation: 1,
            bound_at_ms: now,
            last_seen_ms: now,
            expires_at_ms: now + 60_000,
            hits: 1,
            stood_in: false,
        }],
        &[NodePenaltyDto {
            codex_grant: Default::default(),
            node_key: node_key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm-wake"),
            model_scope: CompactString::const_new("*"),
            reason: CompactString::const_new("rate_limit_429"),
            cooldown_until_ms: now + 60_000,
            ladder_step: 1,
            permanent: false,
            updated_at_ms: now,
        }],
        &[],
    );

    let wake = engine.persistence_wake();
    let del_resp = engine.delete_sticky(&StickyQuery {
        pool_id: Some(PoolId::from("pool_wake")),
        session_id: Some(CompactString::const_new("sess-wake")),
        record_reset: Some(true),
        ..Default::default()
    });
    assert_eq!(del_resp.deleted, 1);
    tokio::time::timeout(std::time::Duration::from_millis(100), wake.notified())
        .await
        .expect("delete_sticky must wake persistence_wake");

    let unrest_resp = engine.unrest(UnrestRequest {
        node_key,
        model_scope: None,
        permanent_only: false,
        clear_ban: false,
        credential_replaced: false,
    });
    assert!(unrest_resp.cleared_cooldowns >= 1);
    tokio::time::timeout(std::time::Duration::from_millis(100), wake.notified())
        .await
        .expect("unrest must wake persistence_wake");
}

#[tokio::test]
async fn codex_live_snapshot_tracks_recent_sessions_separate_from_inflight_and_reports_recent_rpm()
{
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let node_key = NodeKey::from("codex_vm:vm-c1");
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: PoolId::from("__virtual_codex__"),
            slug: CompactString::const_new("__virtual_codex__"),
            name: CompactString::const_new("Virtual Legacy Codex"),
            provider_scope: ProviderScope::Openai,
            main_pool: Some(MainPoolKind::Openai),
            unbound_idle_first_window_seconds: 0,
            session_sticky_enabled: true,
            session_ttl_seconds: 86_400,
            members: vec![PoolMemberConfig {
                node_key: node_key.clone(),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("vm-c1"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            }],
            ..Default::default()
        }],
        nodes: vec![BackendNodeConfig {
            node_key: node_key.clone(),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("vm-c1"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai")),
            owner_id: Some(CompactString::const_new("__platform__")),
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Auto7dReset,
            weight_tier: 5,
            auto_weight_tier: Some(5),
            sub_weight: 10,
            supported_models: Vec::new(),
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                max_sessions: 6,
                ..Default::default()
            },
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: Some(CompactString::const_new("acct-c1")),
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        }],
        codex_quota: scheduler_proto::CodexQuotaPolicy {
            daily_session_limit: 10,
            ..Default::default()
        },
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-c1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: node_key.clone(),
                schedulable: Some(true),
                proxy_ready: Some(true),
                ..Default::default()
            }],
        },
    );

    let mut req_a = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
    req_a.request_id = CompactString::const_new("req-codex-alpha");
    req_a.model_family = ModelFamily::Openai;
    req_a.protocol = CompactString::const_new("openai");
    req_a.session_id = CompactString::const_new("sess-alpha");
    req_a.session_id_source = Some(CompactString::const_new("explicit"));
    let mut req_b = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
    req_b.request_id = CompactString::const_new("req-codex-beta");
    req_b.model_family = ModelFamily::Openai;
    req_b.protocol = CompactString::const_new("openai");
    req_b.session_id = CompactString::const_new("sess-beta");
    req_b.session_id_source = Some(CompactString::const_new("explicit"));

    let lease_a = engine.acquire(req_a).await.expect("acquire sess-alpha");
    let lease_b = engine.acquire(req_b).await.expect("acquire sess-beta");

    let live1 = engine.live_snapshot();
    let n1 = live1
        .nodes
        .iter()
        .find(|n| n.node_key == node_key)
        .expect("codex node");
    assert_eq!(n1.in_flight, 2);
    assert_eq!(n1.active_sessions, 2);
    assert_eq!(n1.recent_rpm, 2);
    assert_eq!(
        engine.daily_session_counts("acct-c1", node_key.as_str(), "UTC", clock.current_ms()),
        (0, 2)
    );

    let ca = engine.commit(scheduler_proto::CommitRequest {
        lease_id: lease_a.lease_id.clone(),
    });
    assert!(ca.ok && ca.committed);
    engine.release(ReleaseRequest {
        lease_id: lease_a.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let live2 = engine.live_snapshot();
    let n2 = live2
        .nodes
        .iter()
        .find(|n| n.node_key == node_key)
        .expect("codex node");
    assert_eq!(n2.in_flight, 1);
    assert_eq!(n2.active_sessions, 1);
    assert_eq!(n2.sessions.len(), 1);
    let sb = n2
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-beta")
        .expect("sess-beta active");
    assert_eq!(sb.inflight, 1);
    assert_eq!(
        engine.daily_session_counts("acct-c1", node_key.as_str(), "UTC", clock.current_ms()),
        (1, 1)
    );

    let cb = engine.commit(scheduler_proto::CommitRequest {
        lease_id: lease_b.lease_id.clone(),
    });
    assert!(cb.ok && cb.committed);
    engine.release(ReleaseRequest {
        lease_id: lease_b.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let live3 = engine.live_snapshot();
    let n3 = live3
        .nodes
        .iter()
        .find(|n| n.node_key == node_key)
        .expect("codex node");
    assert_eq!(n3.in_flight, 0);
    assert_eq!(n3.active_sessions, 0);
    assert_eq!(
        engine.daily_session_counts("acct-c1", node_key.as_str(), "UTC", clock.current_ms()),
        (2, 0)
    );

    clock.advance_ms(5 * 60 * 1_000 + 1);
    let live4 = engine.live_snapshot();
    let n4 = live4
        .nodes
        .iter()
        .find(|n| n.node_key == node_key)
        .expect("codex node");
    assert_eq!(n4.in_flight, 0);
    assert_eq!(n4.active_sessions, 0);
    assert!(n4.sessions.is_empty());
    assert_eq!(n4.recent_rpm, 0);
}

#[tokio::test]
async fn codex_live_snapshot_does_not_double_count_stand_in_session() {
    let clock = Arc::new(crate::ManualClock::new(1_700_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let key_a = NodeKey::from("codex_vm:c-a");
    let key_b = NodeKey::from("codex_vm:c-b");
    let make_node = |key: &NodeKey, id: &str| BackendNodeConfig {
        node_key: key.clone(),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        provider: Provider::Openai,
        protocol: Some(CompactString::const_new("openai")),
        owner_id: Some(CompactString::const_new("__platform__")),
        plan_tier: Some(CompactString::const_new("plus")),
        weight_tier: 5,
        weight_tier_mode: WeightTierMode::Manual,
        auto_weight_tier: None,
        sub_weight: 10,
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            max_sessions: 10,
            ..Default::default()
        },
        enabled: true,
        supported_models: Vec::new(),
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: Vec::new(),
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
    };
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: PoolId::from("__virtual_codex__"),
            slug: CompactString::const_new("__virtual_codex__"),
            name: CompactString::const_new("Virtual Legacy Codex"),
            provider_scope: ProviderScope::Openai,
            main_pool: Some(MainPoolKind::Openai),
            session_sticky_enabled: true,
            session_ttl_seconds: 86_400,
            unbound_idle_first_window_seconds: 15,
            members: vec![
                PoolMemberConfig {
                    node_key: key_a.clone(),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("c-a"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                },
                PoolMemberConfig {
                    node_key: key_b.clone(),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("c-b"),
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
        nodes: vec![make_node(&key_a, "c-a"), make_node(&key_b, "c-b")],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-standin"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![
                NodeTelemetryUpdate {
                    node_key: key_a.clone(),
                    schedulable: Some(true),
                    proxy_ready: Some(true),
                    ..Default::default()
                },
                NodeTelemetryUpdate {
                    node_key: key_b.clone(),
                    schedulable: Some(true),
                    proxy_ready: Some(true),
                    ..Default::default()
                },
            ],
        },
    );

    let mut req1 = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
    req1.request_id = CompactString::const_new("req-si-1");
    req1.model_family = ModelFamily::Openai;
    req1.protocol = CompactString::const_new("openai");
    req1.session_id = CompactString::const_new("sess-standin");
    req1.session_id_source = Some(CompactString::const_new("explicit"));
    req1.exclude_nodes = vec![key_b.clone()];
    let l1 = engine.acquire(req1).await.expect("acquire c-a");
    assert_eq!(l1.selected_node.node_key, key_a);
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: l1.lease_id.clone(),
            })
            .committed
    );
    engine.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });

    {
        let rt_a = engine.nodes.get(&key_a).expect("node a");
        let mut st = rt_a.inner.lock();
        st.node_cooldown_until_ms = clock.current_ms() + 60_000;
        st.node_cooldown_reason = Some(CompactString::const_new("rate_limited"));
        st.sync_fast(&rt_a.fast);
    }
    let mut req2 = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
    req2.request_id = CompactString::const_new("req-si-2");
    req2.model_family = ModelFamily::Openai;
    req2.protocol = CompactString::const_new("openai");
    req2.session_id = CompactString::const_new("sess-standin");
    req2.session_id_source = Some(CompactString::const_new("explicit"));
    let l2 = engine.acquire(req2).await.expect("acquire stand-in c-b");
    assert_eq!(l2.selected_node.node_key, key_b);
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: l2.lease_id.clone(),
            })
            .committed
    );
    engine.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });

    let live = engine.live_snapshot();
    let na = live.nodes.iter().find(|n| n.node_key == key_a).unwrap();
    let nb = live.nodes.iter().find(|n| n.node_key == key_b).unwrap();
    assert_eq!(
        na.active_sessions, 0,
        "pinned node must not double-count session currently served by stand-in"
    );
    assert_eq!(nb.active_sessions, 1);
    assert_eq!(nb.sessions[0].session_id, "sess-standin");
}

#[tokio::test]
async fn codex_live_snapshot_retains_uncommitted_ok_release_and_non_sticky_session() {
    let clock = Arc::new(crate::ManualClock::new(1_700_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let key = NodeKey::from("codex_vm:c-nosticky");
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: PoolId::from("__virtual_codex__"),
            slug: CompactString::const_new("__virtual_codex__"),
            name: CompactString::const_new("Virtual Legacy Codex"),
            provider_scope: ProviderScope::Openai,
            main_pool: Some(MainPoolKind::Openai),
            session_sticky_enabled: false,
            session_ttl_seconds: 86_400,
            unbound_idle_first_window_seconds: 15,
            members: vec![PoolMemberConfig {
                node_key: key.clone(),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("c-nosticky"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            }],
            ..Default::default()
        }],
        nodes: vec![BackendNodeConfig {
            node_key: key.clone(),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("c-nosticky"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai")),
            owner_id: Some(CompactString::const_new("__platform__")),
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier: 5,
            weight_tier_mode: WeightTierMode::Manual,
            auto_weight_tier: None,
            sub_weight: 10,
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                max_sessions: 10,
                ..Default::default()
            },
            enabled: true,
            supported_models: Vec::new(),
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        }],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-ns"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: key.clone(),
                schedulable: Some(true),
                proxy_ready: Some(true),
                ..Default::default()
            }],
        },
    );

    let mut req = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
    req.request_id = CompactString::const_new("req-ns-1");
    req.model_family = ModelFamily::Openai;
    req.protocol = CompactString::const_new("openai");
    req.session_id = CompactString::const_new("sess-uncommitted");
    req.session_id_source = Some(CompactString::const_new("explicit"));
    let lease = engine.acquire(req).await.expect("acquire");
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });

    let live1 = engine.live_snapshot();
    let n1 = live1.nodes.iter().find(|n| n.node_key == key).unwrap();
    assert_eq!(n1.in_flight, 0);
    assert_eq!(n1.active_sessions, 0);
    assert!(serde_json::to_value(n1).unwrap()["max_subagents_per_session"].is_null());
    assert_eq!(n1.sessions[0].session_id, "sess-uncommitted");
    assert_eq!(n1.sessions[0].inflight, 0);
    assert_eq!(n1.held_sessions, Some(0));
    assert_eq!(n1.sessions[0].held_until_ms, None);
    assert_eq!(
        n1.sessions[0].recent_until_ms,
        Some(clock.current_ms() + 15_000)
    );

    engine.delete_sticky(&scheduler_proto::StickyQuery {
        node_key: Some(key.clone()),
        ..Default::default()
    });
    let live2 = engine.live_snapshot();
    let n2 = live2.nodes.iter().find(|n| n.node_key == key).unwrap();
    assert_eq!(n2.active_sessions, 0);
    assert!(n2.sessions.is_empty());
}

#[tokio::test]
async fn codex_recent_sessions_excludes_synthetic_one_shot_ids_and_retains_stable_sessions() {
    let clock = Arc::new(crate::ManualClock::new(1_700_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let key = NodeKey::from("codex_vm:c-synth");
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: PoolId::from("__virtual_codex__"),
            slug: CompactString::const_new("__virtual_codex__"),
            name: CompactString::const_new("Virtual Legacy Codex"),
            provider_scope: ProviderScope::Openai,
            main_pool: Some(MainPoolKind::Openai),
            session_sticky_enabled: true,
            session_ttl_seconds: 86_400,
            unbound_idle_first_window_seconds: 15,
            members: vec![PoolMemberConfig {
                node_key: key.clone(),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("c-synth"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            }],
            ..Default::default()
        }],
        nodes: vec![BackendNodeConfig {
            node_key: key.clone(),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("c-synth"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai")),
            owner_id: Some(CompactString::const_new("__platform__")),
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier: 5,
            weight_tier_mode: WeightTierMode::Manual,
            auto_weight_tier: None,
            sub_weight: 10,
            capacity: NodeCapacityConfig {
                max_concurrency: 8,
                max_sessions: 10,
                ..Default::default()
            },
            enabled: true,
            supported_models: Vec::new(),
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        }],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-synth"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: key.clone(),
                schedulable: Some(true),
                proxy_ready: Some(true),
                ..Default::default()
            }],
        },
    );

    for (idx, source) in ["generated_random", "derived_ephemeral"].iter().enumerate() {
        let mut req = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
        req.request_id = CompactString::from(format!("req-oneshot-{idx}"));
        req.model_family = ModelFamily::Openai;
        req.protocol = CompactString::const_new("openai");
        req.session_id = CompactString::from(format!("oneshot-uuid-{idx}"));
        req.session_id_source = Some(CompactString::from(*source));
        let lease = engine.acquire(req).await.expect("acquire one-shot");
        let during = engine.live_snapshot();
        let nd = during.nodes.iter().find(|n| n.node_key == key).unwrap();
        assert_eq!(
            nd.in_flight, 1,
            "one-shot {source} should show in_flight while running"
        );
        assert!(
            engine
                .commit(scheduler_proto::CommitRequest {
                    lease_id: lease.lease_id.clone(),
                })
                .committed
        );
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        let after = engine.live_snapshot();
        let na = after.nodes.iter().find(|n| n.node_key == key).unwrap();
        assert_eq!(na.in_flight, 0);
        assert_eq!(
            na.active_sessions, 0,
            "synthetic source {source} must NOT be retained in codex_recent_sessions after release"
        );
        assert!(na.sessions.is_empty());
    }

    for (idx, (sid, source)) in [
        ("sess-explicit-1", "explicit"),
        ("sess-derived-2", "derived_multi_turn"),
    ]
    .iter()
    .enumerate()
    {
        let mut req = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
        req.request_id = CompactString::from(format!("req-stable-{idx}"));
        req.model_family = ModelFamily::Openai;
        req.protocol = CompactString::const_new("openai");
        req.session_id = CompactString::from(*sid);
        req.session_id_source = Some(CompactString::from(*source));
        let lease = engine.acquire(req).await.expect("acquire stable");
        assert!(
            engine
                .commit(scheduler_proto::CommitRequest {
                    lease_id: lease.lease_id.clone(),
                })
                .committed
        );
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }

    let after_stable = engine.live_snapshot();
    let ns = after_stable
        .nodes
        .iter()
        .find(|n| n.node_key == key)
        .unwrap();
    assert_eq!(ns.in_flight, 0);
    assert_eq!(ns.active_sessions, 2);
    let sids: Vec<&str> = ns.sessions.iter().map(|s| s.session_id.as_str()).collect();
    assert!(sids.contains(&"sess-explicit-1"));
    assert!(sids.contains(&"sess-derived-2"));

    let mut snap_hold = engine.config_snapshot().raw.clone();
    snap_hold.config_version = 2;
    snap_hold.pools[0].unbound_idle_first_window_seconds = 300;
    engine.sync_config(scheduler_proto::ConfigSyncRequest {
        config_version: 2,
        config_snapshot: snap_hold,
    });
    let mut hold_req = minimal_acquire_req("__virtual_codex__", "gpt-5.4");
    hold_req.request_id = CompactString::const_new("req-oneshot-hold");
    hold_req.model_family = ModelFamily::Openai;
    hold_req.protocol = CompactString::const_new("openai");
    hold_req.session_id = CompactString::const_new("oneshot-hold-uuid");
    hold_req.session_id_source = Some(CompactString::const_new("generated_random"));
    let hold_lease = engine.acquire(hold_req).await.expect("acquire hold");
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: hold_lease.lease_id.clone(),
            })
            .committed
    );
    engine.release(ReleaseRequest {
        lease_id: hold_lease.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let after_hold = engine.live_snapshot();
    let nh = after_hold.nodes.iter().find(|n| n.node_key == key).unwrap();
    assert_eq!(nh.in_flight, 0);
    assert_eq!(
        nh.active_sessions, 2,
        "synthetic generated_random must not leak into held_seats when unbound_idle_first_window_seconds > 0"
    );
    assert!(
        !nh.sessions
            .iter()
            .any(|s| s.session_id == "oneshot-hold-uuid")
    );
}

fn seat_test_pool(
    id: &str,
    node_key: &str,
    node_id: &str,
    idle_window_secs: u64,
    ttl_secs: u64,
) -> PoolConfig {
    PoolConfig {
        id: CompactString::from(id),
        intra_tier_strategy: scheduler_proto::IntraTierStrategy::Balanced,
        session_sticky_enabled: true,
        session_ttl_seconds: ttl_secs,
        unbound_idle_first_window_seconds: idle_window_secs,
        session_overflow_policy: scheduler_proto::SessionOverflowPolicy::SpillImmediately,
        queue_wait_ms: 0,
        members: vec![PoolMemberConfig {
            node_key: CompactString::from(node_key),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(node_id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        }],
        ..Default::default()
    }
}

fn seat_test_node(
    node_key: &str,
    node_id: &str,
    max_concurrency: u32,
    max_sessions: u32,
    max_primary: Option<u32>,
    max_subagents: Option<u32>,
) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: CompactString::from(node_key),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(node_id),
        provider: Provider::Anthropic,
        protocol: Some(CompactString::const_new("anthropic")),
        owner_id: None,
        plan_tier: Some(CompactString::const_new("max")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 8,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        quota_override: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        capacity: NodeCapacityConfig {
            sticky_overflow: 0,
            max_concurrency,
            max_sessions,
            max_primary_sessions: max_primary,
            max_subagents_per_session: max_subagents,
            max_rpm: None,
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
    }
}

#[tokio::test]
async fn codex_stateless_requests_honor_balanced_fill_and_cache_first_strategies() {
    use scheduler_proto::IntraTierStrategy;

    let make_engine = |strategy: IntraTierStrategy| {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let nodes = ["vm-a", "vm-b", "vm-c"]
            .into_iter()
            .map(|id| BackendNodeConfig {
                node_key: CompactString::from(format!("codex_vm:{id}")),
                node_type: NodeType::CodexVm,
                node_id: CompactString::from(id),
                provider: Provider::Openai,
                protocol: Some(CompactString::const_new("openai")),
                owner_id: None,
                plan_tier: Some(CompactString::const_new("prolite")),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 10,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 20,
                    max_sessions: 20,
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
            })
            .collect();
        let members = ["vm-a", "vm-b", "vm-c"]
            .into_iter()
            .enumerate()
            .map(|(idx, id)| PoolMemberConfig {
                node_key: CompactString::from(format!("codex_vm:{id}")),
                node_type: NodeType::CodexVm,
                node_id: CompactString::from(id),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: idx as i32,
            })
            .collect();
        engine.bootstrap(BootstrapRequest {
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes,
                pools: vec![PoolConfig {
                    id: PoolId::from("__virtual_codex__"),
                    slug: CompactString::const_new("__virtual_codex__"),
                    name: CompactString::const_new("Virtual Legacy Codex"),
                    enabled: true,
                    intra_tier_strategy: strategy,
                    session_sticky_enabled: true,
                    session_ttl_seconds: 86_400,
                    unbound_idle_first_window_seconds: 0,
                    members,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        engine
    };

    let run_stateless = |idx: usize| {
        let mut req = minimal_acquire_req("__virtual_codex__", "gpt-6.3-astra");
        req.request_id = CompactString::from(format!("req-stateless-{idx}"));
        req.model_family = ModelFamily::Openai;
        req.protocol = CompactString::const_new("openai");
        req.session_id = CompactString::from(format!("rand-uuid-{idx}"));
        req.session_id_source = Some(CompactString::const_new("generated_random"));
        req.skip_session_gate = true;
        req
    };

    let balanced = make_engine(IntraTierStrategy::Balanced);
    let mut balanced_counts: std::collections::BTreeMap<String, usize> = Default::default();
    for i in 0..9 {
        let lease = balanced
            .acquire(run_stateless(i))
            .await
            .expect("balanced codex acquire must succeed");
        *balanced_counts
            .entry(lease.selected_node.node_id.to_string())
            .or_default() += 1;
        balanced.commit(scheduler_proto::CommitRequest {
            lease_id: lease.lease_id.clone(),
        });
        balanced.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    assert_eq!(balanced_counts.get("vm-a").copied(), Some(3));
    assert_eq!(balanced_counts.get("vm-b").copied(), Some(3));
    assert_eq!(balanced_counts.get("vm-c").copied(), Some(3));

    let fill = make_engine(IntraTierStrategy::Fill);
    let mut fill_counts: std::collections::BTreeMap<String, usize> = Default::default();
    for i in 0..6 {
        let lease = fill
            .acquire(run_stateless(i))
            .await
            .expect("fill codex acquire must succeed");
        *fill_counts
            .entry(lease.selected_node.node_id.to_string())
            .or_default() += 1;
        fill.commit(scheduler_proto::CommitRequest {
            lease_id: lease.lease_id.clone(),
        });
        fill.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    assert_eq!(fill_counts.get("vm-a").copied(), Some(6));
    assert_eq!(fill_counts.get("vm-b").copied(), None);
    assert_eq!(fill_counts.get("vm-c").copied(), None);

    let cache_first = make_engine(IntraTierStrategy::CacheFirst);
    let mut cf_counts: std::collections::BTreeMap<String, usize> = Default::default();
    for i in 0..6 {
        let lease = cache_first
            .acquire(run_stateless(i))
            .await
            .expect("cache_first codex acquire must succeed");
        *cf_counts
            .entry(lease.selected_node.node_id.to_string())
            .or_default() += 1;
        cache_first.commit(scheduler_proto::CommitRequest {
            lease_id: lease.lease_id.clone(),
        });
        cache_first.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    assert_eq!(cf_counts.get("vm-a").copied(), Some(2));
    assert_eq!(cf_counts.get("vm-b").copied(), Some(2));
    assert_eq!(cf_counts.get("vm-c").copied(), Some(2));
}

#[tokio::test]
async fn kernel_local_cooldown_parks_the_slot_for_every_model_until_it_expires() {
    let clock = Arc::new(crate::ManualClock::new(10_000));
    let engine = SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn crate::Clock>,
    );
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let ids = [("claude_vm:vm-a", "vm-a", 5), ("claude_vm:vm-b", "vm-b", 1)];
    let nodes = ids
        .iter()
        .map(|&(key, id, tier)| BackendNodeConfig {
            weight_tier: tier,
            ..seat_test_node(key, id, 8, 100, None, None)
        })
        .collect();
    let members = ids
        .iter()
        .map(|&(key, id, _)| PoolMemberConfig {
            node_key: NodeKey::from(key),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        })
        .collect();
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes,
            pools: vec![PoolConfig {
                id: PoolId::from("pool-gate"),
                members,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let req = |id: &str, model: &str| {
        let mut r = minimal_acquire_req("pool-gate", model);
        r.request_id = CompactString::from(id);
        r.session_id = CompactString::from(id);
        r.is_fable_model = model.contains("fable");
        r
    };
    let fail = |lease_id, retry_after_sec, signature: &str| {
        engine.release(ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(429),
            error_class: Some(scheduler_proto::ErrorClass::RateLimit429),
            error_signature: Some(signature.to_owned()),
            retry_after_sec: Some(retry_after_sec),
            ..Default::default()
        });
    };
    let succeed = |lease_id| {
        engine.release(ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    };
    let view = |key: &str| {
        engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key.as_str() == key)
            .expect("node present")
    };
    let control_plane_park = |key: &str, until_ms: u64, reason: Option<&'static str>| {
        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from(key),
                    temp_unschedulable_until_ms: Some(Some(until_ms)),
                    temp_unschedulable_reason: Some(reason.map(CompactString::const_new)),
                    ..Default::default()
                }],
            },
        );
    };

    let pinned = engine.acquire(req("r0", "claude-opus-5-5")).await.unwrap();
    assert_eq!(pinned.selected_node.node_id, "vm-a");
    succeed(pinned.lease_id);

    let first = engine.acquire(req("r1", "claude-fable-5-2")).await.unwrap();
    let second = engine.acquire(req("r2", "claude-opus-5-5")).await.unwrap();
    assert_eq!(first.selected_node.node_id, "vm-a");
    assert_eq!(second.selected_node.node_id, "vm-a");

    fail(second.lease_id, 120, "kernel_local_rate_limit");
    let parked = view("claude_vm:vm-a");
    assert!(parked.restricted);
    assert_eq!(parked.restriction_until_ms, Some(130_000));
    assert_eq!(parked.active_model_cooldowns, 0);
    assert_eq!(parked.node_cooldown_until_ms, 0);
    assert_eq!(parked.sink_seq, 0);
    assert_eq!(parked.consecutive_failures, 0);

    for session in ["r0", "r2"] {
        let mut next = req(session, "claude-opus-5-5");
        next.request_id = CompactString::from(format!("{session}-next"));
        let moved = engine.acquire(next).await.unwrap();
        assert_eq!(moved.selected_node.node_id, "vm-b", "{session}");
        succeed(moved.lease_id);
    }

    fail(first.lease_id, 200, "rate_limit_error");

    let other = engine.acquire(req("r3", "claude-opus-5-5")).await.unwrap();
    assert_eq!(other.selected_node.node_id, "vm-b");
    fail(other.lease_id, 30, "kernel_local_rate_limit");

    for (id, model, wait_sec) in [
        ("r4", "claude-fable-5-2", 30),
        ("r5", "claude-opus-5-5", 29),
    ] {
        match engine.acquire(req(id, model)).await {
            Err(ScheduleError::PoolExhausted {
                retry_after_sec, ..
            }) => assert_eq!(retry_after_sec, Some(wait_sec)),
            other => panic!("{model}: no slot may be probed while parked, got {other:?}"),
        }
        clock.advance_ms(1_500);
    }

    control_plane_park("claude_vm:vm-b", 0, None);
    assert!(engine.acquire(req("r6", "claude-opus-5-5")).await.is_err());

    clock.advance_ms(27_100);
    let back = engine.acquire(req("r7", "claude-opus-5-5")).await.unwrap();
    assert_eq!(back.selected_node.node_id, "vm-b");
    succeed(back.lease_id);

    control_plane_park("claude_vm:vm-b", 100_000, Some("verification_required"));
    assert!(engine.acquire(req("r8", "claude-opus-5-5")).await.is_err());

    engine.unrest(UnrestRequest {
        node_key: NodeKey::from("claude_vm:vm-a"),
        model_scope: None,
        permanent_only: false,
        clear_ban: false,
        credential_replaced: false,
    });
    let restarted = engine.acquire(req("r9", "claude-opus-5-5")).await.unwrap();
    assert_eq!(restarted.selected_node.node_id, "vm-a");
}

#[tokio::test]
async fn codex_single_model_turn_rate_limit_cools_only_that_model_while_real_quota_exhaustion_cools_node()
 {
    let clock = Arc::new(crate::ManualClock::new(1_700_000_000_000));
    let engine = SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn crate::Clock>,
    );
    let make_codex = |id: &str, tier: u16| BackendNodeConfig {
        node_key: NodeKey::from(format!("codex_vm:{id}")),
        node_type: NodeType::CodexVm,
        node_id: CompactString::from(id),
        provider: Provider::Openai,
        protocol: Some(CompactString::const_new("openai.responses")),
        weight_tier: tier,
        plan_tier: Some(CompactString::const_new("pro_lite")),
        ..seat_test_node(&format!("codex_vm:{id}"), id, 15, 0, None, None)
    };
    let members = [("vm-04", 1), ("vm-06", 2)]
        .into_iter()
        .map(|(id, order)| PoolMemberConfig {
            node_key: NodeKey::from(format!("codex_vm:{id}")),
            node_type: NodeType::CodexVm,
            node_id: CompactString::from(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        })
        .collect();
    let mut snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![make_codex("vm-04", 10), make_codex("vm-06", 5)],
        pools: vec![PoolConfig {
            id: PoolId::from("__virtual_codex__"),
            provider_scope: ProviderScope::Openai,
            members,
            ..Default::default()
        }],
        ..Default::default()
    };
    snap.credential_health.codex = scheduler_proto::CredentialHealthMode::Enforce;
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-codex-single-model"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });
    engine.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: ["codex_vm:vm-04", "codex_vm:vm-06"]
            .into_iter()
            .map(|nk| NodeTelemetryUpdate {
                node_key: NodeKey::from(nk),
                quota_util_5h_pct: Some(10.0),
                quota_util_7d_pct: Some(5.0),
                quota_reset_7d_at_ms: Some(Some(
                    engine.now_ms()
                        + if nk.ends_with("04") {
                            3_600_000
                        } else {
                            180_000_000
                        },
                )),
                ..Default::default()
            })
            .collect(),
    });

    let req = |id: &str, model: &str| {
        let mut r = minimal_acquire_req("__virtual_codex__", model);
        r.request_id = CompactString::from(id);
        r.session_id = CompactString::from(id);
        r.model_family = ModelFamily::Openai;
        r.protocol = CompactString::const_new("openai.responses");
        r
    };
    let view = |key: &str| {
        engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key.as_str() == key)
            .expect("node present")
    };

    let l1 = engine
        .acquire(req("r-astra-1", "gpt-6-astra"))
        .await
        .unwrap();
    assert_eq!(l1.selected_node.node_id, "vm-04");
    engine.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(scheduler_proto::ErrorClass::RateLimit429),
        error_signature: Some(
            crate::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE.to_owned(),
        ),
        error_message: Some(
            r#"{"error":{"type":"rate_limit_error","code":"turn_rate_limit_exceeded","message":"Codex is at capacity, please try again later"}}"#
                .to_owned(),
        ),
        quota_exhausted_confirmed: Some(false),
        ..Default::default()
    });

    let vm04 = view("codex_vm:vm-04");
    assert_eq!(
        vm04.node_cooldown_until_ms, 0,
        "single-model capacity 429 must not apply whole-node cooldown"
    );
    assert_eq!(vm04.node_cooldown_reason, None);
    assert_eq!(vm04.sink_seq, 0, "must not arm whole-node 429 sink");
    assert!(
        !vm04.restricted,
        "panel /live must not mark the whole slot restricted: reasons={:?}",
        vm04.restrict_reasons
    );
    assert!(vm04.restrict_reasons.is_empty());
    assert_eq!(vm04.active_model_cooldowns, 1);
    assert_eq!(vm04.model_cooldowns[0].model_scope, "gpt-6-astra");
    assert_eq!(
        vm04.model_cooldowns[0].reason,
        crate::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE
    );
    let drained_single = engine
        .drain_persistence(scheduler_proto::DrainRequest::default())
        .unwrap();
    assert!(
        !drained_single
            .penalty_upserts
            .iter()
            .any(|p| p.model_scope == "*"),
        "single-model capacity 429 must not persist whole-node penalty"
    );

    let l_astra_2 = engine
        .acquire(req("r-astra-2", "gpt-6-astra"))
        .await
        .unwrap();
    assert_eq!(l_astra_2.selected_node.node_id, "vm-06");
    let l_63 = engine
        .acquire(req("r-63-1", "gpt-6.3-astra"))
        .await
        .unwrap();
    assert_eq!(
        l_63.selected_node.node_id, "vm-04",
        "healthy model gpt-6.3-astra must remain schedulable on vm-04"
    );
    engine.release(ReleaseRequest {
        lease_id: l_63.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    engine.release(ReleaseRequest {
        lease_id: l_astra_2.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });

    clock.advance_ms(16_000);
    let l_astra_back = engine
        .acquire(req("r-astra-3", "gpt-6-astra"))
        .await
        .unwrap();
    assert_eq!(l_astra_back.selected_node.node_id, "vm-04");
    engine.release(ReleaseRequest {
        lease_id: l_astra_back.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });

    let l_quota = engine
        .acquire(req("r-quota-1", "gpt-6-astra"))
        .await
        .unwrap();
    assert_eq!(l_quota.selected_node.node_id, "vm-04");
    engine.release(ReleaseRequest {
        lease_id: l_quota.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(scheduler_proto::ErrorClass::QuotaExhausted),
        error_signature: Some("quota_exhausted".to_owned()),
        error_message: Some("The usage limit has been reached".to_owned()),
        retry_after_sec: Some(3600),
        quota_exhausted_confirmed: Some(true),
        ..Default::default()
    });

    let vm04_exhausted = view("codex_vm:vm-04");
    assert!(
        vm04_exhausted.node_cooldown_until_ms > clock.current_ms(),
        "real whole-account quota exhaustion must apply whole-node cooldown"
    );
    assert_eq!(
        vm04_exhausted.node_cooldown_reason.as_deref(),
        Some("quota_exhausted")
    );
    assert!(vm04_exhausted.restricted);
    assert!(
        vm04_exhausted
            .restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
    );
    let drained_quota = engine
        .drain_persistence(scheduler_proto::DrainRequest::default())
        .unwrap();
    assert!(drained_quota.penalty_upserts.iter().any(|p| {
        p.node_key == "codex_vm:vm-04" && p.model_scope == "*" && p.reason == "quota_exhausted"
    }));

    for (id, model) in [
        ("r-after-q-1", "gpt-6-astra"),
        ("r-after-q-2", "gpt-6.3-astra"),
    ] {
        let acq = engine.acquire(req(id, model)).await.unwrap();
        assert_eq!(
            acq.selected_node.node_id, "vm-06",
            "whole-account quota exhaustion on vm-04 must block {model} and route to vm-06"
        );
        engine.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
}

fn credential_engine(
    node: NodeType,
    host: bool,
) -> (
    SchedulerEngine,
    Arc<crate::ManualClock>,
    AcquireRequest,
    NodeKey,
) {
    let (provider, family, model, protocol) = match node {
        NodeType::ClaudeVm => (
            "anthropic",
            ModelFamily::Claude,
            "claude-sonnet-4",
            "anthropic",
        ),
        NodeType::CodexVm => ("openai", ModelFamily::Openai, "gpt-5.4", "openai.responses"),
        NodeType::GeminiEnv => ("google", ModelFamily::Gemini, "gemini-2.5-pro", "gemini"),
        _ => unreachable!(),
    };
    let key = NodeKey::from(format!("{}:test", node.as_str()));
    let clock = Arc::new(crate::ManualClock::new(1_790_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut config: ConfigSnapshot = serde_json::from_value(serde_json::json!({
        "config_version":1,
        "pools":[{"id":"p", "provider_scope":provider, "main_pool":provider,
            "members":[{"node_key":key,"node_type":node,"node_id":"test"}]}],
        "nodes":[{"node_key":key,"node_type":node,"node_id":"test","provider":provider}]
    }))
    .unwrap();
    if node == NodeType::CodexVm {
        config.codex_grant_versions.insert(key.clone(), 1);
    }
    if host {
        config
            .gemini_turn_bindings
            .insert(key.clone(), Default::default());
    }
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    if host {
        engine.observe_health(scheduler_proto::HealthObserveRequest {
            node_key: key.clone(),
            source: "model_test".into(),
            http_status: Some(200),
            ..Default::default()
        });
    }
    let mut req = minimal_acquire_req("p", model);
    req.model_family = family;
    req.protocol = protocol.into();
    (engine, clock, req, key)
}

#[tokio::test]
async fn explicit_gemini_bans_reach_both_channels_and_breaker() {
    for host in [false, true] {
        for code in [
            "permanent_ban",
            "gemini_account_tos_disabled",
            "TOS_VIOLATION",
            "account_suspended",
            " Account_Banned ",
            "GEMINI_ACCOUNT_SUSPENDED",
        ] {
            let (engine, clock, mut req, key) = credential_engine(NodeType::GeminiEnv, host);
            let lease = engine.acquire(req.clone()).await.unwrap();
            clock.advance_ms(1);
            engine.release(ReleaseRequest {
                lease_id: lease.lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(403),
                error_class: Some(ErrorClass::PermanentBan),
                error_signature: Some(code.into()),
                ..Default::default()
            });
            let verdict = engine
                .health_tracker
                .verdict_for(&key, engine.now_ms())
                .unwrap();
            assert_eq!(
                verdict.credential,
                credential_health::CredentialState::Banned,
                "{host} {code}"
            );
            assert!(
                verdict
                    .findings
                    .iter()
                    .any(|f| f.code == credential_health::ReasonCode::AccountBanned)
            );
            assert_eq!(
                engine.health_tracker.breaker_snapshot_json(engine.now_ms())["gemini"]["incident_count"],
                1
            );
            assert!(engine.live_snapshot().nodes[0].permanent_unschedulable);
            req.request_id = "after-ban".into();
            assert!(engine.acquire(req).await.is_err());
        }
    }
}

#[tokio::test]
async fn explicit_revocation_blocks_first_failure_until_replacement() {
    for node in [NodeType::CodexVm, NodeType::ClaudeVm] {
        for (class, code) in [
            (ErrorClass::AuthError, "oauth_revoked"),
            (
                ErrorClass::PermanentBan,
                if node == NodeType::ClaudeVm {
                    "oauth_invalid_grant"
                } else {
                    "token_invalidated"
                },
            ),
        ] {
            let (engine, clock, mut req, key) = credential_engine(node, false);
            let lease = engine.acquire(req.clone()).await.unwrap();
            engine.release(ReleaseRequest {
                lease_id: lease.lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(401),
                error_class: Some(class),
                error_signature: Some(code.into()),
                ..Default::default()
            });
            let live = &engine.live_snapshot().nodes[0];
            assert_eq!(
                live.unschedulable_reason.as_deref(),
                Some("oauth_revoked"),
                "{node:?} {class:?}"
            );
            assert!(!live.schedulable && !live.permanent_unschedulable);
            clock.advance_ms(120_000);
            req.request_id = "blocked".into();
            assert!(engine.acquire(req.clone()).await.is_err());
            assert!(
                engine
                    .credential_replaced(scheduler_proto::HealthCredentialReplacedRequest {
                        node_key: key,
                        ..Default::default()
                    })
                    .cleared
            );
            req.request_id = "replaced".into();
            engine.acquire(req).await.unwrap();
        }
    }
}

#[tokio::test]
async fn explicit_revocation_from_old_lease_does_not_lock_new_credentials() {
    for node in [NodeType::GeminiEnv, NodeType::CodexVm, NodeType::ClaudeVm] {
        let host = node == NodeType::GeminiEnv;
        let (engine, clock, mut req, key) = credential_engine(node, host);
        let lease = engine.acquire(req.clone()).await.unwrap();
        clock.advance_ms(10);
        if node == NodeType::ClaudeVm {
            engine.update_telemetry_from(
                TelemetrySource::ControlPlane,
                TelemetryBatchRequest {
                    source: TelemetrySource::ControlPlane,
                    nodes: vec![NodeTelemetryUpdate {
                        node_key: key.clone(),
                        credential_rotated_at_ms: Some(engine.now_ms()),
                        ..Default::default()
                    }],
                },
            );
        } else {
            let mut config = engine.config_snapshot().raw.clone();
            config.config_version = 2;
            if host {
                config
                    .gemini_turn_bindings
                    .get_mut(&key)
                    .unwrap()
                    .credential_generation = Some("new".into());
            } else {
                config.codex_grant_versions.insert(key.clone(), 2);
            }
            engine.sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: 2,
                config_snapshot: config,
            });
            if host {
                engine.observe_health(scheduler_proto::HealthObserveRequest {
                    node_key: key.clone(),
                    source: "model_test".into(),
                    http_status: Some(200),
                    raw_json: Some(serde_json::json!({"credential_generation":"new"})),
                    ..Default::default()
                });
            }
        }
        clock.advance_ms(10);
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(if host {
                ErrorClass::PermanentBan
            } else {
                ErrorClass::AuthError
            }),
            error_signature: Some(
                if host {
                    "gemini_account_suspended"
                } else {
                    "oauth_revoked"
                }
                .into(),
            ),
            ..Default::default()
        });
        assert!(
            !engine
                .health_tracker
                .verdict_for(&key, engine.now_ms())
                .is_some_and(|v| v.quarantined),
            "{node:?}"
        );
        req.request_id = "fresh".into();
        engine.acquire(req).await.unwrap();
    }
}

#[tokio::test]
async fn explicit_revocation_does_not_include_transient_errors() {
    for (node, host) in [
        (NodeType::CodexVm, false),
        (NodeType::ClaudeVm, false),
        (NodeType::GeminiEnv, false),
        (NodeType::GeminiEnv, true),
    ] {
        for (status, class, code) in [
            (401, ErrorClass::AuthError, None),
            (401, ErrorClass::AuthError, Some("access_token_expired")),
            (403, ErrorClass::Client4xx, Some("permission_denied")),
            (
                403,
                ErrorClass::Client4xx,
                Some("account_banned_temporarily"),
            ),
            (502, ErrorClass::Transport, Some("network_error")),
        ] {
            let (engine, _, req, key) = credential_engine(node, host);
            let lease = engine.acquire(req).await.unwrap();
            engine.release(ReleaseRequest {
                lease_id: lease.lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(status),
                error_class: Some(class),
                error_signature: code.map(str::to_owned),
                ..Default::default()
            });
            let live = &engine.live_snapshot().nodes[0];
            assert!(!live.permanent_unschedulable, "{key} {code:?}");
            if node == NodeType::GeminiEnv && !host && status == 401 {
                assert_eq!(
                    live.unschedulable_reason.as_deref(),
                    Some("reauth_required")
                );
            } else {
                assert!(live.schedulable, "{key} {code:?}");
            }
        }
    }
}

#[tokio::test]
async fn explicit_relogin_fences_pending_revocation_even_in_same_millisecond() {
    for node in [NodeType::ClaudeVm, NodeType::CodexVm, NodeType::GeminiEnv] {
        let (engine, _, mut req, key) = credential_engine(node, false);
        let lease = engine.acquire(req.clone()).await.unwrap();
        engine.credential_replaced(scheduler_proto::HealthCredentialReplacedRequest {
            node_key: key.clone(),
            ..Default::default()
        });
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::PermanentBan),
            error_signature: Some(
                if node == NodeType::GeminiEnv {
                    "account_banned"
                } else {
                    "oauth_revoked"
                }
                .into(),
            ),
            ..Default::default()
        });
        req.request_id = "after-relogin".into();
        engine.acquire(req).await.unwrap();
    }
}
