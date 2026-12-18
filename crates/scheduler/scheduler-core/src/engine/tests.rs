use super::*;
use compact_str::CompactString;
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, BootstrapRequest, ConfigSnapshot, DrainRequest,
    MainPoolKind, MemberRole, ModelFamily, NodeCapacityConfig, NodeKey, NodePenaltyDto,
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

#[test]
fn gemini_generic_403_keeps_dataplane_latch_open() {
    for (status, code, locked) in [
        (403, "upstream_403", false),
        (403, "upstream_403_empty", false),
        (403, "gemini_auth_failed", true),
        (403, "crag_license_denied", true),
        (401, "unauthenticated", true),
    ] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let node_key = NodeKey::from("gemini_env:observe");
        let node = engine.get_or_ensure_node_state(&node_key);
        engine.observe_health(scheduler_proto::HealthObserveRequest {
            node_key,
            source: "inference".into(),
            http_status: Some(status),
            error_code: Some(code.into()),
            ..Default::default()
        });
        let state = node.inner.lock();
        assert_eq!(state.dataplane_locked_unschedulable, locked, "{code}");
        assert_eq!(state.schedulable, !locked, "{code}");
    }
}

#[tokio::test]
async fn gemini_stale_success_cannot_clear_new_credential_lock() {
    let clock = Arc::new(crate::ManualClock::new(1_790_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let key = NodeKey::from("gemini_env:g1");
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: serde_json::from_value(serde_json::json!({
            "pools": [{
                "id": "google", "provider_scope": "google", "main_pool": "google",
                "members": [{"node_key": key, "node_type": "gemini_env", "node_id": "g1"}]
            }],
            "nodes": [{"node_key": key, "node_type": "gemini_env", "node_id": "g1", "provider": "google"}]
        })).unwrap(),
        ..Default::default()
    });
    let mut req = minimal_acquire_req("google", "gemini-2.5-pro");
    req.model_family = ModelFamily::Gemini;
    req.protocol = "gemini".into();
    let failed = engine.acquire(req.clone()).await.unwrap();
    let rt = engine.get_or_ensure_node_state(&key);

    // Split the successful turn at the boundary between the tracker and the node lock.
    let generation = rt.inner.lock().credential_lock_generation;
    let out = engine.health_tracker.observe_inference_success(
        NodeType::GeminiEnv,
        &key,
        &engine.config.load().raw,
        &engine.delta_ring,
        engine.now_ms(),
    );
    assert!(out.accepted > 0 && !out.verdict.unwrap().quarantined);
    clock.advance_ms(1);
    engine.release(ReleaseRequest {
        lease_id: failed.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(scheduler_proto::ErrorClass::AuthError),
        error_signature: Some("license_invalid".into()),
        ..Default::default()
    });
    {
        let mut st = rt.inner.lock();
        assert_eq!(st.unschedulable_reason.as_deref(), Some("reauth_required"));
        st.recover_gemini_inference_lock(generation);
        st.sync_fast(&rt.fast);
    }
    clock.advance_ms(600_001);
    let verdict = engine
        .health_tracker
        .verdict_for(&key, engine.now_ms())
        .unwrap();
    assert!(verdict.quarantined);
    req.request_id = "after-cooldown".into();
    let result = engine.acquire(req).await;
    assert!(
        matches!(result, Err(ScheduleError::PoolExhausted { .. })),
        "{result:?}"
    );
    let mut st = rt.inner.lock();
    let current = st.credential_lock_generation;
    assert_ne!(current, generation);
    st.recover_gemini_inference_lock(current);
    let refresh = NodeTelemetryUpdate {
        node_key: key,
        schedulable: Some(true),
        unschedulable_reason: Some(None),
        ..Default::default()
    };
    st.apply_telemetry_scoped(&refresh, false, TelemetrySource::DataPlane);
    assert!(!st.schedulable);
    assert_eq!(st.unschedulable_reason.as_deref(), Some("reauth_required"));
}

#[test]
fn gemini_stale_success_cannot_clear_renewed_telemetry_lock() {
    let mut st = crate::node_state::NodeMutable::default();
    let update = NodeTelemetryUpdate {
        node_key: "gemini_env:g1".into(),
        schedulable: Some(false),
        unschedulable_reason: Some(Some("auth_dead".into())),
        ..Default::default()
    };
    st.apply_telemetry_scoped(&update, false, TelemetrySource::DataPlane);
    let generation = st.credential_lock_generation;
    st.apply_telemetry_scoped(&update, false, TelemetrySource::DataPlane);
    st.recover_gemini_inference_lock(generation);
    assert!(!st.schedulable);
    st.recover_gemini_inference_lock(st.credential_lock_generation);
    assert!(st.schedulable);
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

    // Hosted Node bootstrap supersedes DB hydration and blocks subsequent DB overwrites.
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

    // Switching to Standby must immediately block persistence drain even without Node bootstrap.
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

    // Promoting back to Leader re-enables persistence drain.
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

    // Seed a sticky binding and a penalty via hydrate, then verify delete_sticky & unrest wake persistence_wake.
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
