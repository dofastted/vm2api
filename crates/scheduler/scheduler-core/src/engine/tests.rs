use super::*;
mod seats;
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
            stand_in_node: None,
            is_primary: true,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: Default::default(),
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

    // Both requests in flight -> 2 in_flight, 2 active_sessions, 2 recent_rpm, 2 pending daily sessions.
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

    // A zero idle window disables recent-session retention on Codex too.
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

    // Accounting survives seat release.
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

    // Advance past the RPM window.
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

    // Pin sess-standin to c-a first.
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

    // Put c-a into temporary node cooldown so the next turn stands in on c-b while keeping pin on c-a.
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

    // Release with Ok WITHOUT calling commit() and with session_sticky_enabled == false.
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
    assert_eq!(n1.active_sessions, 1);
    assert!(serde_json::to_value(n1).unwrap()["max_subagents_per_session"].is_null());
    assert_eq!(n1.sessions[0].session_id, "sess-uncommitted");
    assert_eq!(n1.sessions[0].inflight, 0);
    assert_eq!(n1.held_sessions, Some(0));
    assert_eq!(n1.sessions[0].held_until_ms, None);
    assert_eq!(
        n1.sessions[0].recent_until_ms,
        Some(clock.current_ms() + 15_000)
    );

    // delete_sticky by node_key clears retained Codex sessions too.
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

    // 1. Synthetic one-shot sources (`generated_random`, `derived_ephemeral`) appear in
    //    `in_flight` while executing, but are NOT retained in `codex_recent_sessions` after release.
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

    // 2. Genuine/sticky sessions (`explicit`, `derived_multi_turn`) ARE retained for 5 minutes.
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

    // 3. Even when a custom OpenAI pool configures `unbound_idle_first_window_seconds > 0`,
    //    synthetic one-shot IDs must NOT leak into `held_seats` / `live_snapshot().sessions`.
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
async fn self_parent_is_primary_and_queue_depth_tracks_cancelled_children() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    let key = "claude_vm:seat1";
    let mut pool = seat_test_pool("p", key, "seat1", 10, 60);
    pool.queue_wait_ms = 5_000;
    pool.queue_max = 8;
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![seat_test_node(key, "seat1", 2, 1, Some(1), Some(3))],
            ..Default::default()
        },
        ..Default::default()
    });
    let mut root = minimal_acquire_req("p", "claude-sonnet-4-6");
    root.parent_session_id = Some(root.session_id.clone());
    let parent = engine.acquire(root.clone()).await.unwrap();
    assert!(engine.live_snapshot().nodes[0].sessions[0].is_primary);
    engine.commit(scheduler_proto::CommitRequest {
        lease_id: parent.lease_id.clone(),
    });
    let mut child = root.clone();
    child.request_id = "child".into();
    child.session_id = "child".into();
    child.no_queue = false;
    let running = engine.acquire(child.clone()).await.unwrap();
    let queued = || {
        let snapshot = engine.live_snapshot();
        let row = snapshot.nodes[0]
            .sessions
            .iter()
            .find(|s| s.session_id == root.session_id)
            .unwrap();
        serde_json::to_value(row).unwrap()["subagents_queued"].clone()
    };
    {
        child.request_id = "gate".into();
        let mut gate = std::pin::pin!(engine.acquire(child.clone()));
        tokio::select! {biased; result = &mut gate => panic!("unexpected {result:?}"), _ = tokio::task::yield_now() => {}}
        assert_eq!(queued(), 1);
        child.request_id = "pool".into();
        child.session_id = "other".into();
        let mut pool = std::pin::pin!(engine.acquire(child));
        tokio::select! {biased; result = &mut pool => panic!("unexpected {result:?}"), _ = tokio::task::yield_now() => {}}
        assert_eq!(queued(), 2);
        engine.release(ReleaseRequest {
            lease_id: running.lease_id,
            outcome: ReleaseOutcome::Aborted,
            ..Default::default()
        });
    }
    assert_eq!(queued(), 0);
    let n = &engine.live_snapshot().nodes[0];
    assert_eq!((n.in_flight, n.sessions[0].subagents_running), (1, 0));
    engine.release(ReleaseRequest {
        lease_id: parent.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let n = serde_json::to_value(&engine.live_snapshot().nodes[0]).unwrap();
    assert_eq!(n["online_sessions"], 0);
    assert_eq!(n["held_sessions"], 1);
    let mut config_snapshot = engine.config_snapshot().raw.clone();
    config_snapshot.pools[0].unbound_idle_first_window_seconds = 0;
    engine.sync_config(scheduler_proto::ConfigSyncRequest {
        config_version: 2,
        config_snapshot,
    });
    assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 0);
}

#[tokio::test]
async fn children_keep_one_online_root_after_parent_exit_and_release_on_switch() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    let key = "claude_vm:seat1";
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![seat_test_pool("p", key, "seat1", 0, 60)],
            nodes: vec![seat_test_node(key, "seat1", 8, 1, Some(1), Some(3))],
            ..Default::default()
        },
        ..Default::default()
    });
    let root = minimal_acquire_req("p", "claude-sonnet-4-6");
    let parent = engine.acquire(root.clone()).await.unwrap();
    let mut children = Vec::new();
    for id in ["first", "second", "third"] {
        let mut child = root.clone();
        child.request_id = id.into();
        child.session_id = id.into();
        child.parent_session_id = Some(root.session_id.clone());
        children.push(engine.acquire(child).await.unwrap());
    }
    let mut parallel = root.clone();
    parallel.request_id = "parallel-child-turn".into();
    parallel.session_id = "first".into();
    parallel.parent_session_id = Some(root.session_id.clone());
    parallel.skip_session_gate = true;
    let concurrent = engine
        .acquire(parallel)
        .await
        .expect("the same agent reuses its child slot");
    engine.release(ReleaseRequest {
        lease_id: concurrent.lease_id,
        outcome: ReleaseOutcome::Timeout,
        ..Default::default()
    });
    engine.release(ReleaseRequest {
        lease_id: parent.lease_id,
        outcome: ReleaseOutcome::Aborted,
        ..Default::default()
    });
    let n = &engine.live_snapshot().nodes[0];
    assert_eq!((n.active_sessions, n.active_primary_sessions), (1, 1));
    let row = n
        .sessions
        .iter()
        .find(|s| s.session_id == root.session_id)
        .unwrap();
    assert_eq!(row.subagents_running, 3);
    let mut next_turn = root;
    next_turn.request_id = "next-turn".into();
    let next = engine.acquire(next_turn).await.unwrap();
    for child in children {
        engine
            .release_node_slot_keeping_gate(&child.lease_id)
            .unwrap();
    }
    engine
        .release_node_slot_keeping_gate(&next.lease_id)
        .unwrap();
    let n = &engine.live_snapshot().nodes[0];
    assert_eq!(
        (n.in_flight, n.active_sessions, n.active_primary_sessions),
        (0, 0, 0)
    );
}

#[tokio::test]
async fn child_sticky_survives_restart_without_a_separate_seat() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    let key = "claude_vm:seat1";
    let boot = BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![seat_test_pool("p", key, "seat1", 30, 60)],
            nodes: vec![seat_test_node(key, "seat1", 8, 2, Some(2), Some(3))],
            ..Default::default()
        },
        ..Default::default()
    };
    engine.bootstrap(boot.clone());
    // A child must have a live parent. Leave the root uncommitted so only the child persists.
    let mut root = minimal_acquire_req("p", "claude-sonnet-4-6");
    root.session_id = "root".into();
    root.request_id = "root".into();
    engine.acquire(root).await.unwrap();
    let mut child = minimal_acquire_req("p", "claude-sonnet-4-6");
    child.parent_session_id = Some("root".into());
    let lease = engine.acquire(child).await.unwrap();
    engine.commit(scheduler_proto::CommitRequest {
        lease_id: lease.lease_id.clone(),
    });
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let bindings: Vec<_> = engine
        .session_sticks
        .iter()
        .map(|s| s.value().to_dto(s.key()))
        .collect();
    assert_eq!(bindings.len(), 1);
    let restored = SchedulerEngine::new(EngineOptions::default());
    restored.bootstrap(BootstrapRequest {
        active_sticky_bindings: bindings,
        ..boot
    });
    assert_eq!(restored.live_snapshot().nodes[0].active_sessions, 0);
}

#[tokio::test]
async fn primary_plus_three_subagents_counts_one_primary_and_shares_parent_seat() {
    let clock = Arc::new(crate::ManualClock::new(1_700_100_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let key = "claude_vm:seat1";
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-seat-a"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![seat_test_pool("p_seat", key, "seat1", 300, 3_600)],
            nodes: vec![seat_test_node(key, "seat1", 8, 2, Some(2), Some(3))],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut primary = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
    primary.request_id = CompactString::const_new("req-p1");
    primary.session_id = CompactString::const_new("sess-p1");
    let lp1 = engine.acquire(primary).await.expect("acquire primary");

    let mut sub_leases = Vec::new();
    for i in 1..=3 {
        let mut sub = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
        sub.request_id = CompactString::from(format!("req-s{i}"));
        sub.session_id = CompactString::from(format!("sess-s{i}"));
        sub.parent_session_id = Some(CompactString::const_new("sess-p1"));
        sub_leases.push(
            engine
                .acquire(sub)
                .await
                .unwrap_or_else(|e| panic!("subagent {i} must share parent seat: {e:?}")),
        );
    }

    // 4th subagent must be rejected by max_subagents_per_session = 3.
    let mut sub4 = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
    sub4.request_id = CompactString::const_new("req-s4");
    sub4.session_id = CompactString::const_new("sess-s4");
    sub4.parent_session_id = Some(CompactString::const_new("sess-p1"));
    sub4.no_queue = true;
    assert!(engine.acquire(sub4).await.is_err());

    // A second primary session must still fit because max_sessions=2 & max_primary_sessions=2
    // and P1's 3 subagents share P1's single seat.
    let mut primary2 = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
    primary2.request_id = CompactString::const_new("req-p2");
    primary2.session_id = CompactString::const_new("sess-p2");
    primary2.no_queue = true;
    let lp2 = engine
        .acquire(primary2)
        .await
        .expect("second primary must fit when subagents share P1 seat");

    let live = engine.live_snapshot();
    let n = live.nodes.iter().find(|n| n.node_key == key).unwrap();
    assert_eq!(n.in_flight, 5);
    assert_eq!(
        n.active_sessions, 2,
        "P1+3 subagents + P2 = 2 occupied seats"
    );
    assert_eq!(n.active_primary_sessions, 2);
    assert_eq!(n.max_subagents_per_session, Some(3));
    let p1_entry = n
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-p1")
        .unwrap();
    assert_eq!(p1_entry.subagents_running, 3);

    // Commit and release all 3 subagents: they must NOT leave idle held seats behind.
    for sl in sub_leases {
        assert!(
            engine
                .commit(scheduler_proto::CommitRequest {
                    lease_id: sl.lease_id.clone(),
                })
                .committed
        );
        engine.release(ReleaseRequest {
            lease_id: sl.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    let after_subs = engine.live_snapshot();
    let ns = after_subs.nodes.iter().find(|n| n.node_key == key).unwrap();
    assert_eq!(ns.in_flight, 2);
    assert_eq!(
        ns.active_sessions, 2,
        "subagents must not retain held seats"
    );
    assert_eq!(ns.sessions.len(), 2);

    engine.release(ReleaseRequest {
        lease_id: lp2.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    engine.release(ReleaseRequest {
        lease_id: lp1.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
}

#[tokio::test]
async fn consecutive_turns_reuse_seat_and_held_seat_expires_with_reap() {
    let clock = Arc::new(crate::ManualClock::new(1_700_200_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let key = "claude_vm:seat2";
    // Case 1: hold window = 0 -> immediate release on completion
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-seat-b"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![seat_test_pool("p_seat", key, "seat2", 0, 3_600)],
            nodes: vec![seat_test_node(key, "seat2", 4, 1, Some(1), Some(3))],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    for turn in 1..=5 {
        let mut r = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
        r.request_id = CompactString::from(format!("req-turn-{turn}"));
        r.session_id = CompactString::const_new("sess-main");
        let l = engine.acquire(r).await.expect("consecutive turn");
        assert!(
            engine
                .commit(scheduler_proto::CommitRequest {
                    lease_id: l.lease_id.clone(),
                })
                .committed
        );
        let mid = engine.live_snapshot();
        let nm = mid.nodes.iter().find(|n| n.node_key == key).unwrap();
        assert_eq!(nm.active_primary_sessions, 1);
        engine.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        let end = engine.live_snapshot();
        let ne = end.nodes.iter().find(|n| n.node_key == key).unwrap();
        assert_eq!(ne.in_flight, 0);
        assert_eq!(ne.active_sessions, 0, "hold_window=0 must not hold seat");
        assert_eq!(ne.active_primary_sessions, 0);
    }

    // Case 2: hold window = 300, session_ttl = 15 -> capped at min(300, 15) = 15s, reaped cleanly
    let mut cfg = engine.config_snapshot().raw.clone();
    cfg.config_version = 2;
    cfg.pools[0].unbound_idle_first_window_seconds = 300;
    cfg.pools[0].session_ttl_seconds = 15;
    engine.sync_config(scheduler_proto::ConfigSyncRequest {
        config_version: 2,
        config_snapshot: cfg,
    });
    let mut r = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
    r.request_id = CompactString::const_new("req-hold");
    r.session_id = CompactString::const_new("sess-hold");
    let l = engine.acquire(r).await.expect("acquire hold");
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: l.lease_id.clone(),
            })
            .committed
    );
    engine.release(ReleaseRequest {
        lease_id: l.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    // Still held at +10s
    clock.advance_ms(10_000);
    assert_eq!(
        engine
            .live_snapshot()
            .nodes
            .iter()
            .find(|n| n.node_key == key)
            .unwrap()
            .active_sessions,
        1
    );
    // Expired at +15_001ms -> reap_expired() MUST prune held_seats and update fast counter
    clock.advance_ms(5_001);
    engine.reap_expired();
    let rt = engine.nodes.get(key).unwrap();
    assert_eq!(
        rt.fast
            .occupied_seats_count
            .load(std::sync::atomic::Ordering::Acquire),
        0,
        "reap_expired must prune expired held seats and sync AtomicNodeFast"
    );
    assert_eq!(rt.inner.lock().held_seats.len(), 0);
}

#[tokio::test]
async fn abnormal_releases_clear_committed_held_seat() {
    let clock = Arc::new(crate::ManualClock::new(1_700_300_000_000));
    let engine = SchedulerEngine::with_clock(
        EngineOptions {
            lease_ttl_ms: 5_000,
            ..Default::default()
        },
        clock.clone(),
    );
    let key = "claude_vm:seat3";
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-seat-c"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![seat_test_pool("p_seat", key, "seat3", 300, 3_600)],
            nodes: vec![seat_test_node(key, "seat3", 4, 1, Some(1), Some(3))],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    // 1. Aborted after commit
    let mut r1 = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
    r1.request_id = CompactString::const_new("req-abort");
    r1.session_id = CompactString::const_new("sess-abort");
    let l1 = engine.acquire(r1).await.unwrap();
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: l1.lease_id.clone(),
            })
            .committed
    );
    engine.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Aborted,
        ..Default::default()
    });
    let n1 = engine
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == key)
        .unwrap();
    assert_eq!(n1.in_flight, 0);
    assert_eq!(
        n1.active_sessions, 0,
        "aborted committed request must not leave ghost held seat"
    );

    // 2. Request-scoped 400 error after commit
    let bindings = engine
        .session_sticks
        .iter()
        .map(|s| s.value().to_dto(s.key()))
        .collect();
    let restored = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    restored.bootstrap(BootstrapRequest {
        controller_epoch: "ep-seat-c".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: engine.config_snapshot().raw.clone(),
        active_sticky_bindings: bindings,
        ..Default::default()
    });
    assert_eq!(restored.live_snapshot().nodes[0].active_sessions, 0);
    let mut r2 = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
    r2.request_id = CompactString::const_new("req-err400");
    r2.session_id = CompactString::const_new("sess-err400");
    let l2 = engine.acquire(r2).await.unwrap();
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: l2.lease_id.clone(),
            })
            .committed
    );
    engine.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(400),
        error_class: Some(scheduler_proto::ErrorClass::Client4xx),
        ..Default::default()
    });
    let n2 = engine
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == key)
        .unwrap();
    assert_eq!(n2.in_flight, 0);
    assert_eq!(
        n2.active_sessions, 0,
        "request-scoped error after commit must not leave ghost held seat"
    );

    // 3. Lease timeout reap after commit
    let mut r3 = minimal_acquire_req("p_seat", "claude-sonnet-4-6");
    r3.request_id = CompactString::const_new("req-timeout");
    r3.session_id = CompactString::const_new("sess-timeout");
    let l3 = engine.acquire(r3).await.unwrap();
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: l3.lease_id.clone(),
            })
            .committed
    );
    clock.advance_ms(6_000);
    assert_eq!(engine.reap_expired(), 1);
    let n3 = engine
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == key)
        .unwrap();
    assert_eq!(n3.in_flight, 0);
    assert_eq!(
        n3.active_sessions, 0,
        "timed-out committed lease must not leave ghost held seat"
    );
}

#[tokio::test]
async fn topology_rebuild_respects_sticky_enabled_and_session_ttl_cap() {
    let now = 1_700_400_000_000u64;
    let clock = Arc::new(crate::ManualClock::new(now));
    let key = "claude_vm:seat4";

    // session_sticky_enabled = false -> must NOT create held_seat on rebuild
    let eng_off = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut pool_off = seat_test_pool("p_off", key, "seat4", 300, 3_600);
    pool_off.session_sticky_enabled = false;
    eng_off.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-topo-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool_off],
            nodes: vec![seat_test_node(key, "seat4", 4, 2, None, None)],
            ..Default::default()
        },
        active_sticky_bindings: vec![scheduler_proto::StickyBindingDto {
            stand_in_node: None,
            is_primary: true,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: "caller".into(),
            scope_kind: scheduler_proto::StickyScopeKind::Session,
            pool_id: CompactString::const_new("p_off"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::const_new("s-off"),
            node_key: CompactString::const_new(key),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("seat4"),
            machine_id: None,
            stood_in: false,
            bound_at_ms: now - 1_000,
            last_seen_ms: now - 1_000,
            expires_at_ms: now + 60_000,
            hits: 1,
            generation: 1,
        }],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    assert_eq!(
        eng_off
            .nodes
            .get(key)
            .unwrap()
            .inner
            .lock()
            .held_seats
            .len(),
        0,
        "topology rebuild must not create held seats when session_sticky_enabled=false"
    );

    // session_ttl_seconds = 10 < unbound_idle_first_window_seconds = 300 -> capped at 10s
    let eng_cap = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let pool_cap = seat_test_pool("p_cap", key, "seat4", 300, 10);
    eng_cap.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-topo-2"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool_cap],
            nodes: vec![seat_test_node(key, "seat4", 4, 2, None, None)],
            ..Default::default()
        },
        active_sticky_bindings: vec![scheduler_proto::StickyBindingDto {
            stand_in_node: None,
            is_primary: true,
            raw_session_id: None,
            root_session_id: None,
            idle_since_ms: None,
            held_until_ms: None,
            api_key_id: "caller".into(),
            scope_kind: scheduler_proto::StickyScopeKind::Session,
            pool_id: CompactString::const_new("p_cap"),
            model_family: ModelFamily::Claude,
            identity_id: CompactString::const_new("s-cap"),
            node_key: CompactString::const_new(key),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("seat4"),
            machine_id: None,
            stood_in: false,
            bound_at_ms: now - 1_000,
            last_seen_ms: now - 1_000,
            expires_at_ms: now + 60_000,
            hits: 1,
            generation: 1,
        }],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    let held_until = eng_cap
        .nodes
        .get(key)
        .unwrap()
        .inner
        .lock()
        .held_seats
        .values()
        .next()
        .unwrap()
        .held_until_ms;
    assert_eq!(held_until, (now - 1_000) + 10_000);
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

    // 1. `Balanced` distributes stateless requests smoothly across all 3 same-tier Codex VMs
    //    with zero seat leakage and zero false `PoolExhausted` errors.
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

    // 2. `Fill` deterministically packs sequential stateless requests onto the first top-tier node.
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

    // 3. `CacheFirst` rotates across tied idle Codex VMs for stateless requests.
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
