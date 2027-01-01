use super::fixtures::{BAN_T0, boot_pool, member, node_cfg, release_err, release_ok, req};
use compact_str::CompactString;
use scheduler_core::{Clock, EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn gemini_first_byte_timeouts_never_ban_cool_or_unschedule_the_account() {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 64, 64);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 5, 10, 64, 64);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;
    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;
    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_fb"),
        queue_wait_ms: 0,
        session_sticky_enabled: true,
        session_ttl_seconds: 3600,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![g1, g2],
            pools: vec![pool],
            ..Default::default()
        },
        ..Default::default()
    });
    let gem_req_model = |rid: &str, model: &str, sid: &str| {
        let mut r = req(rid, "p_gem_fb", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };
    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "p_gem_fb", "gemini-3-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r
    };

    let prime = eng
        .acquire(gem_req("fb_prime", "sess_sticky"))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: prime.lease_id.clone(),
    });
    release_ok(&eng, &prime.lease_id);

    let expected_durs = [0u64, 15_000, 30_000, 120_000, 600_000];
    for (i, expected_dur) in expected_durs.into_iter().enumerate() {
        let lease = eng
            .acquire(gem_req(&format!("fb_{i}"), "sess_sticky"))
            .await
            .unwrap();
        assert_eq!(lease.selected_node.node_key, "gemini_env:g1", "round {i}");
        let now = clock.now_ms();
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("first_byte_timeout".to_owned()),
            error_message: Some("native first byte timed out".to_owned()),
            ..Default::default()
        });
        let (cd_until, sink_seq, perm, consec) = eng.node_health_snapshot("gemini_env:g1");
        assert_eq!(sink_seq, 0, "first-byte timeout #{i} must not sink");
        assert!(!perm, "first-byte timeout #{i} must not permanently ban");
        assert_eq!(
            consec, 0,
            "first-byte timeout #{i} must not increment consecutive_failures"
        );
        assert_eq!(
            eng.transient_ban_snapshot("gemini_env:g1").0,
            0,
            "first-byte timeout #{i} must not start transient ban"
        );
        if expected_dur == 0 {
            assert_eq!(cd_until, 0, "1st first-byte timeout must not cool down");
        } else {
            assert_eq!(
                cd_until,
                now + expected_dur,
                "first-byte timeout #{i} must apply C-class stepped backoff {expected_dur}ms"
            );
            clock.advance_ms(expected_dur + 1);
        }
    }
    let live = eng.live_snapshot();
    let g1 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1.active_model_cooldowns, 0, "no model cooldown either");

    let next = eng
        .acquire(gem_req("fb_next", "sess_sticky"))
        .await
        .unwrap();
    assert_eq!(next.selected_node.node_key, "gemini_env:g1");
    assert_eq!(next.prior_node_key.as_deref(), Some("gemini_env:g1"));
    eng.commit(CommitRequest {
        lease_id: next.lease_id.clone(),
    });
    release_ok(&eng, &next.lease_id);

    let after_reset = eng
        .acquire(gem_req("fb_after_reset", "sess_sticky"))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: after_reset.lease_id,
        outcome: ReleaseOutcome::Timeout,
        http_status: Some(504),
        error_class: Some(ErrorClass::Timeout),
        error_signature: Some("first_byte_timeout".to_owned()),
        ..Default::default()
    });
    assert_eq!(eng.node_health_snapshot("gemini_env:g1").0, 0);

    for (i, model) in ["gemini-3-pro", "gemini-3-flash", "gemini-2.5-pro"]
        .iter()
        .enumerate()
    {
        let lease = eng
            .acquire(gem_req_model(
                &format!("to_{i}"),
                model,
                &format!("sess_to_{i}"),
            ))
            .await
            .unwrap();
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("gemini_inference_timeout".to_owned()),
            ..Default::default()
        });
    }
    assert!(
        eng.transient_ban_snapshot("gemini_env:g1").0 > 0,
        "non-first-byte timeouts must still escalate"
    );
}

pub(super) async fn gemini_quota_exhausted_cooldown_refuses_probe_one_until_expiry() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p_gem_429"),
                provider_scope: ProviderScope::Google,
                unbound_idle_first_window_seconds: 0,
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:g1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("g1"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                }],
                ..Default::default()
            }],
            nodes: vec![g1],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let gem_req = |rid: &str, sid: &str| AcquireRequest {
        request_id: CompactString::from(rid),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("p_gem_429"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("p_gem_429")),
            allowed_pool_ids: vec![CompactString::const_new("p_gem_429")],
            ..Default::default()
        },
        model: CompactString::const_new("gemini-4-neon-high"),
        model_family: ModelFamily::Gemini,
        protocol: CompactString::const_new("google"),
        machine_id: None,
        session_id: CompactString::from(sid),
        raw_session_id: None,
        legacy_session_id: None,
        session_id_source: Some(CompactString::const_new("caller")),
        parent_session_id: None,
        is_ephemeral_probe: false,
        no_queue: true,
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
    };

    let l0 = eng.acquire(gem_req("r0", "s1")).await.unwrap();
    assert_eq!(l0.selected_node.node_key, "gemini_env:g1");
    eng.commit(CommitRequest {
        lease_id: l0.lease_id.clone(),
    });
    release_ok(&eng, &l0.lease_id);
    assert_eq!(
        eng.query_sticky(&StickyQuery {
            session_id: Some(CompactString::const_new("s1")),
            ..Default::default()
        })
        .bindings
        .len(),
        1
    );

    let l1 = eng.acquire(gem_req("r1", "s1")).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    let sw_err = eng
        .switch(SwitchRequest {
            release_lease_id: l1.lease_id,
            failure: FailureReport {
                http_status: 429,
                error_class: ErrorClass::QuotaExhausted,
                error_signature: Some("gemini_quota_exhausted".to_owned()),
                error_message: None,
                retry_after_sec: Some(300),
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            },
            next_attempt: AcquireRequest {
                attempt_no: 2,
                ..gem_req("r1", "s1")
            },
        })
        .await
        .unwrap_err();
    assert!(
        matches!(sw_err, ScheduleError::PoolExhausted { .. }),
        "expected PoolExhausted on switch with no alternates, got {sw_err:?}"
    );
    assert!(
        eng.query_sticky(&StickyQuery {
            session_id: Some(CompactString::const_new("s1")),
            ..Default::default()
        })
        .bindings
        .is_empty(),
        "429 switch must unbind stale session stickiness to g1 even when no alternates exist"
    );

    let err = eng.acquire(gem_req("r2", "s2")).await.unwrap_err();
    match err {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain
                    .excluded
                    .iter()
                    .any(|e| e.node == "gemini_env:g1" && e.reason == ExcludeReason::NodeCooldown),
                "expected NodeCooldown exclusion for gemini_env:g1, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted during Gemini 429 cooldown, got {other:?}"),
    }
}

pub(super) async fn gemini_quota_exhausted_group_scope_isolates_3p_and_blocks_argon_and_probe_one()
{
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_group"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);

    let gem_req = |rid: &str, model: &str, group: &str, sid: &str| {
        let mut r = req(rid, "p_gem_group", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r.no_queue = true;
        r.quota_group = Some(CompactString::from(group));
        r
    };

    let l1 = eng
        .acquire(gem_req("r1", "gemini-3.1-pro", "gemini", "s1"))
        .await
        .unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("QUOTA_EXHAUSTED".to_owned()),
        error_message: None,
        retry_after_sec: Some(120),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("group:gemini")),
        exit_id: None,
        ..Default::default()
    });

    assert_eq!(eng.node_health_snapshot("gemini_env:g1").0, 0);
    let live = eng.live_snapshot();
    let g1_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1_live.active_model_cooldowns, 1);
    assert_eq!(g1_live.model_cooldowns.len(), 1);
    assert_eq!(g1_live.model_cooldowns[0].model_scope, "group:gemini");
    assert_eq!(g1_live.model_cooldowns[0].reason, "quota_exhausted");

    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_upserts
            .iter()
            .any(|p| p.node_key == "gemini_env:g1" && p.model_scope == "group:gemini"),
        "expected persisted penalty for group:gemini, got {:?}",
        drained.penalty_upserts
    );

    let l_3p = eng
        .acquire(gem_req("r_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .expect("3p quota group must not be blocked by group:gemini quota_exhausted");
    assert_eq!(l_3p.selected_node.node_key, "gemini_env:g1");
    assert_ne!(l_3p.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &l_3p.lease_id);

    let err_gem = eng
        .acquire(gem_req("r_gem2", "gemini-2.5-flash", "gemini", "s_gem2"))
        .await
        .expect_err("group:gemini quota_exhausted must refuse probeOne");
    match err_gem {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain.excluded.iter().any(|e| {
                    e.node == "gemini_env:g1"
                        && e.reason == ExcludeReason::QuotaExhausted
                        && e.detail.contains("scope=group:gemini")
                }),
                "expected group:gemini QuotaExhausted exclusion, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted, got {other:?}"),
    }

    let err_argon = eng
        .acquire(gem_req(
            "r_argon",
            "gemini-4-argon",
            "gemini-argon-wtu",
            "s_argon",
        ))
        .await
        .expect_err("gemini-argon-wtu must respect shared group:gemini quota_exhausted");
    assert_eq!(err_argon.code(), ErrorCode::PoolExhausted);
}

pub(super) async fn gemini_quota_exhausted_3p_group_scope_keeps_gemini_and_argon_routable() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_3p"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);

    let gem_req = |rid: &str, model: &str, group: &str, sid: &str| {
        let mut r = req(rid, "p_gem_3p", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r.no_queue = true;
        r.quota_group = Some(CompactString::from(group));
        r
    };

    let l1 = eng
        .acquire(gem_req("r_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("gemini_quota_exhausted".to_owned()),
        error_message: Some("Individual quota reached. Resets in 71h59m0s.".to_owned()),
        retry_after_sec: Some(259_140),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("group:3p")),
        exit_id: None,
        ..Default::default()
    });

    assert_eq!(eng.node_health_snapshot("gemini_env:g1").0, 0);
    let live = eng.live_snapshot();
    let g1_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1_live.node_cooldown_until_ms, 0);
    assert_eq!(g1_live.model_cooldowns.len(), 1);
    assert_eq!(g1_live.model_cooldowns[0].model_scope, "group:3p");
    assert_eq!(g1_live.model_cooldowns[0].reason, "quota_exhausted");
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_upserts
            .iter()
            .any(|p| p.node_key == "gemini_env:g1" && p.model_scope == "group:3p"),
        "expected persisted penalty for group:3p, got {:?}",
        drained.penalty_upserts
    );
    assert!(
        !drained.penalty_upserts.iter().any(|p| p.model_scope == "*"),
        "group:3p quota_exhausted must not persist a node-wide penalty"
    );

    for (rid, model, group) in [
        ("r_gem", "gemini-3.1-pro", "gemini"),
        ("r_argon", "gemini-4-argon", "gemini-argon-wtu"),
    ] {
        let lease = eng
            .acquire(gem_req(rid, model, group, rid))
            .await
            .unwrap_or_else(|e| {
                panic!("{model} must not be blocked by group:3p quota_exhausted: {e:?}")
            });
        assert_eq!(lease.selected_node.node_key, "gemini_env:g1");
        assert_ne!(lease.explain.affinity.why, Some(AffinityWhy::ProbeOne));
        release_ok(&eng, &lease.lease_id);
    }

    let err_3p = eng
        .acquire(gem_req("r_gpt", "ag-gpt-oss-120b", "3p", "s_gpt"))
        .await
        .expect_err("group:3p quota_exhausted must block other 3p models");
    match err_3p {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain.excluded.iter().any(|e| {
                    e.node == "gemini_env:g1"
                        && e.reason == ExcludeReason::QuotaExhausted
                        && e.detail.contains("scope=group:3p")
                }),
                "expected group:3p QuotaExhausted exclusion, got {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted, got {other:?}"),
    }
}

fn gemini_health_pool(ids: &[&str]) -> Arc<SchedulerEngine> {
    let mut pool = PoolConfig {
        id: "google".into(),
        provider_scope: ProviderScope::Google,
        main_pool: Some(MainPoolKind::Google),
        queue_wait_ms: 3000,
        recovery_wait_ms: 3000,
        queue_max: 32,
        ..Default::default()
    };
    let mut nodes = Vec::new();
    for id in ids {
        let key = format!("gemini_env:{id}");
        let mut node = node_cfg(&key, id, 5, 10, 1, 16);
        node.node_type = NodeType::GeminiEnv;
        node.provider = Provider::Google;
        nodes.push(node);
        let mut m = member(&key, id, MemberRole::Active, 1);
        m.node_type = NodeType::GeminiEnv;
        pool.members.push(m);
    }
    boot_pool(EngineOptions::default(), pool, nodes, vec![])
}

fn gemini_health_req(id: &str) -> AcquireRequest {
    let mut request = req(id, "google", "gemini-2.5-pro", id);
    request.model_family = ModelFamily::Gemini;
    request.protocol = "gemini".into();
    request.quota_group = Some("gemini".into());
    request
}

pub(super) async fn gemini_health_429_without_delay_cools_only_group() {
    let eng = gemini_health_pool(&["a", "b"]);
    let first = eng.acquire(gemini_health_req("first")).await.unwrap();
    let key = &first.selected_node.node_key;
    release_err(&eng, &first.lease_id, ErrorClass::RateLimit429, 429, None);
    assert!(eng.model_cooldown_until_ms(key, "group:gemini") > 0);
    assert_eq!(
        eng.attempt_cooldown_until(key, "gemini-2.5-pro", None, Some("gemini")),
        Some(eng.model_cooldown_until_ms(key, "group:gemini"))
    );
    assert_eq!(
        eng.attempt_cooldown_until(key, "other", None, Some("3p")),
        None
    );
    assert_eq!(eng.node_health_snapshot(key).0, 0);
    let next = eng.acquire(gemini_health_req("next")).await.unwrap();
    assert_ne!(next.selected_node.node_key, *key);
    release_ok(&eng, &next.lease_id);
}

fn gemini_host() -> SchedulerEngine {
    let mut config = gemini_health_pool(&["a"]).config_snapshot().raw.clone();
    config
        .gemini_turn_bindings
        .insert("gemini_env:a".into(), GeminiTurnBinding::default());
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "model-test".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    engine
}

fn model_result(engine: &SchedulerEngine, status: u16, reason: &str) {
    engine.observe_health(HealthObserveRequest {
        node_key: "gemini_env:a".into(),
        source: "model_test".into(),
        http_status: Some(status),
        upstream_reason: Some(reason.into()),
        raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
        ..Default::default()
    });
}

pub(super) async fn gemini_business_403_requests_one_recheck_without_penalty() {
    let eng = gemini_host();
    model_result(&eng, 200, "");
    for id in ["first", "second"] {
        let lease = eng.acquire(gemini_health_req(id)).await.unwrap();
        release_err(&eng, &lease.lease_id, ErrorClass::AuthError, 403, None);
    }
    assert_eq!(
        eng.gemini_recheck_model("gemini_env:a").as_deref(),
        Some("gemini-2.5-pro")
    );
    model_result(&eng, 200, "");
    assert!(eng.gemini_recheck_model("gemini_env:a").is_none());
    let batch = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(batch.penalty_upserts.is_empty());
    assert!(eng.live_snapshot().nodes[0].schedulable);
}

pub(super) async fn gemini_health_explicit_403_survives_drain_and_hydration() {
    let eng = gemini_host();
    for _ in 0..3 {
        model_result(&eng, 403, "PERMISSION_DENIED");
    }
    let batch = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert_eq!(batch.credential_health_upserts.len(), 1);
    assert!(batch.penalty_upserts.is_empty());
    let restored = gemini_host();
    restored.hydrate_credential_health_states(&batch.credential_health_upserts);
    restored.unrest(UnrestRequest {
        node_key: "gemini_env:a".into(),
        ..Default::default()
    });
    let live = restored.live_snapshot();
    assert!(!live.nodes[0].schedulable);
    assert_eq!(
        live.nodes[0].unschedulable_reason.as_deref(),
        Some("reauth_required")
    );
    let mut request = gemini_health_req("diagnostic");
    request.is_admin_diagnostic = true;
    request.pin_node_key = Some("gemini_env:a".into());
    let lease = restored.acquire(request).await.unwrap();
    release_ok(&restored, &lease.lease_id);
    assert!(!restored.live_snapshot().nodes[0].schedulable);
    model_result(&restored, 200, "");
    assert!(restored.live_snapshot().nodes[0].schedulable);
    restored.hydrate_credential_health_states(&[]);
    assert!(!restored.live_snapshot().nodes[0].schedulable);
}

pub(super) async fn gemini_unrest_keeps_operator_stop_until_explicit_enable() {
    let eng = gemini_host();
    let set_enabled = |enabled: bool| {
        eng.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: "gemini_env:a".into(),
                    schedulable: Some(enabled),
                    unschedulable_reason: Some((!enabled).then(|| "manual_off".into())),
                    ..Default::default()
                }],
            },
        );
    };
    model_result(&eng, 200, "");
    set_enabled(false);
    eng.unrest(UnrestRequest {
        node_key: "gemini_env:a".into(),
        credential_replaced: true,
        ..Default::default()
    });
    model_result(&eng, 200, "");
    let live = eng.live_snapshot();
    assert!(!live.nodes[0].schedulable);
    assert_eq!(
        live.nodes[0].unschedulable_reason.as_deref(),
        Some("manual_off")
    );
    set_enabled(true);
    assert!(eng.live_snapshot().nodes[0].schedulable);
}

pub(super) async fn gemini_explicit_reauth_outlives_inflight_success() {
    let eng = gemini_host();
    model_result(&eng, 200, "");
    let turn = eng.acquire(gemini_health_req("live")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    model_result(&eng, 401, "invalid_grant");
    release_ok(&eng, &turn.lease_id);
    assert_eq!(
        eng.live_snapshot().nodes[0].unschedulable_reason.as_deref(),
        Some("reauth_required")
    );
}

pub(super) async fn gemini_health_conflict_escapes_sticky_slot() {
    let eng = gemini_health_pool(&["a", "b"]);
    let first = eng.acquire(gemini_health_req("sticky")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: first.lease_id.clone(),
    });
    release_ok(&eng, &first.lease_id);
    let mut continuation = gemini_health_req("second");
    continuation.session_id = "sticky".into();
    let second = eng.acquire(continuation.clone()).await.unwrap();
    assert_eq!(second.selected_node.node_key, first.selected_node.node_key);
    eng.release(ReleaseRequest {
        lease_id: second.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(503),
        error_class: Some(ErrorClass::KernelBusy),
        error_signature: Some("gemini_environment_conflict".into()),
        ..Default::default()
    });
    continuation.request_id = "third".into();
    let next = eng.acquire(continuation).await.unwrap();
    assert_ne!(next.selected_node.node_key, first.selected_node.node_key);
    release_ok(&eng, &next.lease_id);
}

pub(super) async fn gemini_health_queue_wakes_and_measures_both_modes() {
    for kind in [QueueKind::Capacity, QueueKind::Recovery] {
        let eng = gemini_health_pool(&["a"]);
        let first = eng.acquire(gemini_health_req("first")).await.unwrap();
        if kind == QueueKind::Recovery {
            release_err(
                &eng,
                &first.lease_id,
                ErrorClass::QuotaExhausted,
                429,
                Some(2),
            );
        }
        let waiter = tokio::spawn({
            let eng = eng.clone();
            async move { eng.acquire(gemini_health_req("waiter")).await }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while eng.pool_queue_depth("google") == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Pass 2 ticket");
        tokio::time::sleep(Duration::from_millis(30)).await;
        if kind == QueueKind::Recovery {
            eng.unrest(UnrestRequest {
                node_key: "gemini_env:a".into(),
                ..Default::default()
            });
        } else {
            release_ok(&eng, &first.lease_id);
        }
        let result = waiter.await.unwrap().unwrap();
        assert_eq!(result.explain.queue_kind, Some(kind));
        assert!(result.explain.pool_queue_wait_ms.unwrap() >= 25);
        assert_eq!(eng.pool_queue_depth("google"), 0);
        release_ok(&eng, &result.lease_id);
    }
}

pub(super) async fn gemini_transient_rate_limit_429_allows_probe_one_and_recovers_group_cooldown() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 5, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_rl"),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);

    let gem_req = |rid: &str, model: &str, group: &str, sid: &str| {
        let mut r = req(rid, "p_gem_rl", model, sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("google");
        r.no_queue = true;
        r.quota_group = Some(CompactString::from(group));
        r
    };

    let l1 = eng
        .acquire(gem_req("rl1", "gemini-3.1-pro", "gemini", "s1"))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: Some("RATE_LIMIT_EXCEEDED".to_owned()),
        error_message: None,
        retry_after_sec: Some(90),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None, // inferred as group:gemini from lease.quota_group
        exit_id: None,
        ..Default::default()
    });
    assert!(
        eng.node_health_snapshot("gemini_env:g1").1 > 0,
        "429 must sink node"
    );
    let _ = eng.drain_persistence(DrainRequest::default()).unwrap();

    let l_3p = eng
        .acquire(gem_req("rl_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .unwrap();
    assert_ne!(l_3p.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &l_3p.lease_id);

    let probe = eng
        .acquire(gem_req("rl_probe", "gemini-2.5-pro", "gemini", "s2"))
        .await
        .expect("transient rate_limit_429 must allow half-open probeOne");
    assert_eq!(probe.explain.affinity.why, Some(AffinityWhy::ProbeOne));

    eng.commit(CommitRequest {
        lease_id: probe.lease_id.clone(),
    });
    release_ok(&eng, &probe.lease_id);
    let live = eng.live_snapshot();
    let g1_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1_live.active_model_cooldowns, 0);
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_deletes
            .iter()
            .any(|d| d.node_key == "gemini_env:g1" && d.model_scope == "group:gemini"),
        "expected penalty_delete for group:gemini after probe recovery, got {:?}",
        drained.penalty_deletes
    );
}

pub(super) async fn gemini_live_snapshot_does_not_false_flag_quota_exhausted_at_95pct_and_idle_first_applies()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 8, 10, 8, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 8, 10, 8, 16);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 0);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 1);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_live"),
        provider_scope: ProviderScope::Google,
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 3_600,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2], vec![]);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g1"),
            quota_util_5h_pct: Some(96.0),
            ..Default::default()
        }],
    });
    let live = eng.live_snapshot();
    let pool_snap = live
        .pools
        .iter()
        .find(|p| p.pool_id == "p_gem_live")
        .unwrap();
    let g1_entry = pool_snap
        .ranked_nodes
        .iter()
        .find(|r| r.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(
        g1_entry.exclude_reason, None,
        "GeminiEnv at 96% shared quota must not be falsely excluded as quota_exhausted in /live"
    );

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("gemini_env:g1"),
            quota_util_5h_pct: Some(0.0),
            ..Default::default()
        }],
    });
    let mut r1 = req("if_1", "p_gem_live", "gemini-3.1-pro", "sess_a");
    r1.model_family = ModelFamily::Gemini;
    r1.protocol = CompactString::const_new("google");
    let l1 = eng.acquire(r1).await.unwrap();
    let occupied_key = l1.selected_node.node_key.clone();
    let expected_idle = if occupied_key == "gemini_env:g1" {
        "gemini_env:g2"
    } else {
        "gemini_env:g1"
    };

    let mut r2 = req("if_2", "p_gem_live", "gemini-3.1-pro", "sess_b");
    r2.model_family = ModelFamily::Gemini;
    r2.protocol = CompactString::const_new("google");
    let l2 = eng.acquire(r2).await.unwrap();
    assert_eq!(
        l2.selected_node.node_key, expected_idle,
        "unbound GeminiEnv session must pick idle account ahead of occupied account"
    );
    assert!(
        matches!(
            l2.explain.affinity.why,
            Some(AffinityWhy::UnboundIdleFirst | AffinityWhy::UnboundSkipOccupied)
        ),
        "expected idle-first affinity reason, got {:?}",
        l2.explain.affinity.why
    );
    release_ok(&eng, &l1.lease_id);
    release_ok(&eng, &l2.lease_id);
}

pub(super) async fn gemini_explicit_star_quota_exhausted_cools_entire_node_across_all_models_without_probe_or_failure_count()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 1, 10, 2, 4);
    g1.node_type = NodeType::GeminiEnv;
    let m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_star"),
        provider_scope: ProviderScope::Google,
        members: vec![m1],
        ..Default::default()
    };

    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![g1],
            pools: vec![pool],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut r1 = req("iq_1", "p_gem_star", "gemini-3.1-pro", "sess_iq_1");
    r1.model_family = ModelFamily::Gemini;
    r1.quota_group = Some(CompactString::const_new("gemini"));
    r1.model_group = Some("gemini-3.1-pro".to_owned());
    r1.protocol = CompactString::const_new("google");
    let l1 = eng.acquire(r1).await.unwrap();

    eng.release(ReleaseRequest {
        lease_id: l1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("gemini_quota_exhausted".to_owned()),
        error_message: Some("Individual quota reached. Resets in 159h48m18s.".to_owned()),
        retry_after_sec: Some(575_298),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: Some(CompactString::const_new("*")),
        exit_id: None,
        ..Default::default()
    });

    let snap = eng.live_snapshot();
    let n = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert!(
        n.node_cooldown_until_ms > 0,
        "explicit cooldown_scope='*' must apply node-wide cooldown"
    );
    assert_eq!(n.node_cooldown_reason.as_deref(), Some("quota_exhausted"));
    assert_eq!(n.consecutive_failures, 0);

    let mut r2 = req("iq_2", "p_gem_star", "claude-sonnet-4-6", "sess_iq_2");
    r2.model_family = ModelFamily::Claude;
    r2.quota_group = Some(CompactString::const_new("3p"));
    r2.model_group = Some("3p".to_owned());
    r2.protocol = CompactString::const_new("google");
    assert!(
        eng.acquire(r2).await.is_err(),
        "cooled GeminiEnv must not be routed even on a different model_group"
    );
}

pub(super) async fn gemini_20_capacity_5_concurrent_transient_errors_never_lock_pool_and_real_quota_still_cools()
 {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 8, 10, 10, 32);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 8, 10, 10, 32);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_gem_20"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![g1, g2],
            credential_health: CredentialHealthPolicy {
                claude: CredentialHealthMode::Off,
                codex: CredentialHealthMode::Off,
                gemini: CredentialHealthMode::Enforce,
            },
            ..Default::default()
        },
        ..Default::default()
    });

    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "__virtual_gemini__", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::const_new("gemini"));
        r.model_group = Some("gemini".to_owned());
        r.no_queue = true;
        r
    };

    let mut leases = Vec::with_capacity(5);
    for i in 0..5 {
        let acq = eng
            .acquire(gem_req(&format!("burst_{i}"), &format!("sess_burst_{i}")))
            .await
            .expect("initial 5 concurrent acquires must succeed");
        leases.push(acq);
    }

    type FaultSpec = (
        u16,
        ErrorClass,
        &'static str,
        Option<&'static str>,
        Option<u64>,
    );
    let faults: [FaultSpec; 5] = [
        (
            503,
            ErrorClass::KernelBusy,
            "acp_tool_conflict_worker_cap",
            None,
            None,
        ),
        (
            503,
            ErrorClass::KernelBusy,
            "acp_worker_capacity_exhausted",
            None,
            None,
        ),
        (503, ErrorClass::KernelBusy, "queue_full", None, None),
        (
            503,
            ErrorClass::Overloaded529,
            "model_capacity_exhausted",
            Some("MODEL_CAPACITY_EXHAUSTED"),
            None,
        ),
        (
            429,
            ErrorClass::RateLimit429,
            "gemini_rate_limit_429",
            None,
            None,
        ),
    ];
    for (acq, (status, class, sig, up_reason, retry_after)) in leases.into_iter().zip(faults) {
        eng.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(class),
            error_signature: Some(sig.to_owned()),
            error_message: Some(sig.to_owned()),
            upstream_reason: up_reason.map(CompactString::from),
            retry_after_sec: retry_after,
            ..Default::default()
        });
    }

    for nk in ["gemini_env:g1", "gemini_env:g2"] {
        let (ban_until, ban_cause, _) = eng.transient_ban_snapshot(nk);
        assert_eq!(ban_until, 0, "{nk} must not enter TransientBan");
        assert_eq!(ban_cause, None, "{nk} must have no TransientBanCause");
        let (node_cd, _, perm, _) = eng.node_health_snapshot(nk);
        assert_eq!(node_cd, 0, "{nk} must not enter whole-node cooldown");
        assert!(!perm, "{nk} must not be permanently unschedulable");
    }

    let probe = eng
        .acquire(gem_req("anti_avalanche_probe", "sess_anti_avalanche"))
        .await
        .expect("pool must remain dispatchable");
    eng.release(ReleaseRequest {
        lease_id: probe.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(503),
        error_class: Some(ErrorClass::Overloaded529),
        error_signature: Some("model_capacity_exhausted".to_owned()),
        upstream_reason: Some(CompactString::const_new("MODEL_CAPACITY_EXHAUSTED")),
        retry_after_sec: None,
        ..Default::default()
    });

    let mut active_after = Vec::new();
    for i in 0..10 {
        let acq = eng
            .acquire(gem_req(
                &format!("after_avalanche_{i}"),
                &format!("sess_after_av_{i}"),
            ))
            .await
            .expect("last healthy node protected by anti-avalanche must serve all 10 seats");
        active_after.push(acq.lease_id);
    }
    for lid in active_after {
        release_ok(&eng, &lid);
    }

    let mut nodes4 = Vec::new();
    let mut members4 = Vec::new();
    for i in 1..=4 {
        let mut n = node_cfg(&format!("gemini_env:a{i}"), &format!("a{i}"), 8, 10, 5, 32);
        n.node_type = NodeType::GeminiEnv;
        n.provider = Provider::Google;
        let mut m = member(
            &format!("gemini_env:a{i}"),
            &format!("a{i}"),
            MemberRole::Active,
            i,
        );
        m.node_type = NodeType::GeminiEnv;
        nodes4.push(n);
        members4.push(m);
    }
    let pool4 = PoolConfig {
        id: CompactString::const_new("pool_gem_4x5"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: members4,
        ..Default::default()
    };
    let eng4 = boot_pool(EngineOptions::default(), pool4, nodes4, vec![]);
    let gem4 = |rid: &str, sid: &str| {
        let mut r = req(rid, "pool_gem_4x5", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::const_new("gemini"));
        r.model_group = Some("gemini".to_owned());
        r.no_queue = true;
        r
    };
    let mut wave5 = Vec::new();
    for i in 0..5 {
        wave5.push(
            eng4.acquire(gem4(&format!("w5_{i}"), &format!("sw5_{i}")))
                .await
                .unwrap(),
        );
    }
    for (acq, (status, class, sig, up_reason, retry_after)) in wave5.into_iter().zip(faults) {
        eng4.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(class),
            error_signature: Some(sig.to_owned()),
            error_message: Some(sig.to_owned()),
            upstream_reason: up_reason.map(CompactString::from),
            retry_after_sec: retry_after,
            ..Default::default()
        });
    }
    let mut next15 = Vec::with_capacity(15);
    for i in 0..15 {
        let acq = eng4
            .acquire(gem4(&format!("next15_{i}"), &format!("sn15_{i}")))
            .await
            .expect("all 15 remaining concurrent requests must acquire leases immediately");
        next15.push(acq.lease_id);
    }
    assert_eq!(next15.len(), 15);
    for lid in next15 {
        release_ok(&eng4, &lid);
    }

    let mut single_g = node_cfg("gemini_env:gsingle", "gsingle", 8, 10, 5, 16);
    single_g.node_type = NodeType::GeminiEnv;
    single_g.provider = Provider::Google;
    let mut single_m = member("gemini_env:gsingle", "gsingle", MemberRole::Active, 1);
    single_m.node_type = NodeType::GeminiEnv;
    let single_pool = PoolConfig {
        id: CompactString::const_new("pool_gem_single"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: vec![single_m],
        ..Default::default()
    };
    let eng_single = boot_pool(
        EngineOptions::default(),
        single_pool,
        vec![single_g],
        vec![],
    );
    let single_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "pool_gem_single", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::const_new("gemini"));
        r.model_group = Some("gemini".to_owned());
        r.no_queue = true;
        r
    };

    let l_ra30 = eng_single
        .acquire(single_req("ra30_1", "s_ra30"))
        .await
        .unwrap();
    eng_single.release(ReleaseRequest {
        lease_id: l_ra30.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        retry_after_sec: Some(30),
        ..Default::default()
    });
    let live_ra30 = eng_single.live_snapshot();
    let n_ra30 = live_ra30
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:gsingle")
        .unwrap();
    assert!(
        n_ra30.model_cooldowns.iter().any(
            |mc| mc.model_scope == "group:gemini" && mc.cooldown_until_ms > eng_single.now_ms()
        ),
        "Retry-After: 30 MUST still apply hard group:gemini cooldown, got {:?}",
        n_ra30.model_cooldowns
    );

    eng_single.unrest(UnrestRequest {
        node_key: CompactString::const_new("gemini_env:gsingle"),
        clear_ban: true,
        ..Default::default()
    });
    let l_qe = eng_single
        .acquire(single_req("qe_1", "s_qe"))
        .await
        .unwrap();
    eng_single.release(ReleaseRequest {
        lease_id: l_qe.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        retry_after_sec: Some(60),
        ..Default::default()
    });
    let err_qe = eng_single
        .acquire(single_req("qe_2", "s_qe2"))
        .await
        .expect_err("genuine QuotaExhausted must hard-cool and refuse probeOne");
    assert_eq!(err_qe.code(), ErrorCode::PoolExhausted);
}

pub(super) async fn gemini_idle_first_dispersion_and_continuing_node_keys() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 8, 10, 5, 16);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 8, 10, 5, 16);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;

    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("__virtual_gemini__"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        intra_tier_strategy: IntraTierStrategy::CacheFirst,
        session_sticky_enabled: true,
        session_ttl_seconds: 1_800,
        unbound_idle_first_window_seconds: 300,
        queue_wait_ms: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1, g2], vec![]);

    let gem_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "__virtual_gemini__", "gemini-2.5-pro", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.no_queue = true;
        r
    };

    let s1_t1 = eng.acquire(gem_req("s1_t1", "sess_gem_1")).await.unwrap();
    let home_node = s1_t1.selected_node.node_key.clone();
    eng.commit(CommitRequest {
        lease_id: s1_t1.lease_id.clone(),
    });
    release_ok(&eng, &s1_t1.lease_id);

    let live = eng.live_snapshot();
    let home_live = live.nodes.iter().find(|n| n.node_key == home_node).unwrap();
    assert_eq!(
        home_live.active_sessions, 0,
        "an idle session takes no seat"
    );
    assert!(home_live.sessions.is_empty(), "{:?}", home_live.sessions);

    let s2_t1 = eng.acquire(gem_req("s2_t1", "sess_gem_2")).await.unwrap();
    assert_ne!(
        s2_t1.selected_node.node_key, home_node,
        "idle_first must disperse new Gemini session to idle account instead of piling onto the recent home"
    );
    eng.commit(CommitRequest {
        lease_id: s2_t1.lease_id.clone(),
    });
    release_ok(&eng, &s2_t1.lease_id);

    let mut s1_t2_req = gem_req("s1_t2", "sess_gem_1");
    s1_t2_req.continuing_node_keys =
        eng.continuing_node_keys_for_session("sess_gem_1", Some("gemini"));
    let s1_t2 = eng.acquire(s1_t2_req).await.unwrap();
    assert_eq!(
        s1_t2.selected_node.node_key, home_node,
        "Session S1 turn 2 must hit its original Gemini home account"
    );
    release_ok(&eng, &s1_t2.lease_id);
}

pub(super) async fn gemini_20_concurrency_multi_round_mixed_queue_full_and_transient_429_no_leak_no_deadlock()
 {
    let mut nodes = Vec::new();
    let mut members = Vec::new();
    for i in 1..=4 {
        let mut n = node_cfg(&format!("gemini_env:m{i}"), &format!("m{i}"), 8, 10, 5, 32);
        n.node_type = NodeType::GeminiEnv;
        n.provider = Provider::Google;
        let mut m = member(
            &format!("gemini_env:m{i}"),
            &format!("m{i}"),
            MemberRole::Active,
            i,
        );
        m.node_type = NodeType::GeminiEnv;
        nodes.push(n);
        members.push(m);
    }
    let pool = PoolConfig {
        id: CompactString::const_new("pool_gem_steady"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        recovery_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members,
        ..Default::default()
    };
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes,
            ..Default::default()
        },
        ..Default::default()
    });

    for round in 0..5 {
        let mut round_leases = Vec::with_capacity(20);
        for slot in 0..20 {
            let mut r = req(
                &format!("steady_r{round}_s{slot}"),
                "pool_gem_steady",
                "gemini-2.5-pro",
                &format!("sess_steady_{slot}"),
            );
            r.model_family = ModelFamily::Gemini;
            r.protocol = CompactString::const_new("gemini");
            r.quota_group = Some(CompactString::const_new("gemini"));
            r.model_group = Some("gemini".to_owned());
            r.no_queue = true;
            let acq = eng.acquire(r).await.unwrap_or_else(|e| {
                panic!("round {round} slot {slot} must acquire without pool deadlock: {e:?}")
            });
            round_leases.push((slot, acq));
        }

        let limited = round_leases[2].1.selected_node.node_key.clone();
        for (slot, acq) in round_leases {
            if slot < 2 {
                eng.release(ReleaseRequest {
                    lease_id: acq.lease_id,
                    outcome: ReleaseOutcome::Error,
                    http_status: Some(503),
                    error_class: Some(ErrorClass::KernelBusy),
                    error_signature: Some("queue_full".to_owned()),
                    ..Default::default()
                });
            } else if slot == 2 {
                eng.release(ReleaseRequest {
                    lease_id: acq.lease_id,
                    outcome: ReleaseOutcome::Error,
                    http_status: Some(429),
                    error_class: Some(ErrorClass::RateLimit429),
                    retry_after_sec: None,
                    ..Default::default()
                });
            } else {
                eng.commit(CommitRequest {
                    lease_id: acq.lease_id.clone(),
                });
                release_ok(&eng, &acq.lease_id);
            }
        }
        let until = eng.model_cooldown_until_ms(&limited, "group:gemini");
        assert!(until > eng.now_ms());
        clock.set(until + 1);
    }

    let live = eng.live_snapshot();
    for i in 1..=4 {
        let nk = format!("gemini_env:m{i}");
        let node = live.nodes.iter().find(|n| n.node_key == nk).unwrap();
        assert_eq!(
            node.in_flight, 0,
            "{nk} must have zero leaked in_flight leases"
        );
        let (ban_until, _, _) = eng.transient_ban_snapshot(&nk);
        assert_eq!(ban_until, 0, "{nk} must never enter TransientBan");
        let (node_cd, _, _, _) = eng.node_health_snapshot(&nk);
        assert_eq!(node_cd, 0, "{nk} must never enter whole-node cooldown");
    }
}

pub(super) async fn gemini_control_plane_dynamic_telemetry_applies_until_dataplane_reports() {
    let mut g1 = node_cfg("gemini_env:gtel", "gtel", 8, 10, 10, 32);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut m1 = member("gemini_env:gtel", "gtel", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let pool = PoolConfig {
        id: CompactString::const_new("pool_gem_tel"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        unbound_idle_first_window_seconds: 300,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);
    eng.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

    let mut quotas = std::collections::BTreeMap::new();
    quotas.insert(
        "pro".to_owned(),
        ModelGroupQuotaTelemetry {
            remaining_fraction: Some(0.0),
            exhausted: true,
            ..Default::default()
        },
    );
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                runtime_max_concurrency: Some(Some(2)),
                kernel_busy: Some(false),
                model_group_quotas: Some(quotas),
                ..Default::default()
            }],
        },
    );

    let gem_req = |rid: &str, group: &str, sid: &str| {
        let mut r = req(rid, "pool_gem_tel", "gemini-2.5-flash", sid);
        r.model_family = ModelFamily::Gemini;
        r.protocol = CompactString::const_new("gemini");
        r.quota_group = Some(CompactString::from(group));
        r.model_group = Some(group.to_owned());
        r.no_queue = true;
        r
    };

    assert!(
        eng.acquire(gem_req("tel_pro", "pro", "s_pro"))
            .await
            .is_err(),
        "CP-reported exhausted pro model_group_quotas must be honored"
    );

    let l1 = eng
        .acquire(gem_req("tel_f1", "flash", "sf1"))
        .await
        .unwrap();
    let l2 = eng
        .acquire(gem_req("tel_f2", "flash", "sf2"))
        .await
        .unwrap();
    assert!(
        eng.acquire(gem_req("tel_f3", "flash", "sf3"))
            .await
            .is_err(),
        "CP-reported runtime_max_concurrency=2 must cap concurrent acquires at 2"
    );
    release_ok(&eng, &l1.lease_id);
    release_ok(&eng, &l2.lease_id);

    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                kernel_busy: Some(true),
                ..Default::default()
            }],
        },
    );
    let live_busy = eng.live_snapshot();
    assert!(
        live_busy
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:gtel")
            .unwrap()
            .kernel_busy
    );

    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                runtime_max_concurrency: Some(Some(3)),
                kernel_busy: Some(false),
                ..Default::default()
            }],
        },
    );
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:gtel"),
                runtime_max_concurrency: Some(Some(1)),
                kernel_busy: Some(true),
                ..Default::default()
            }],
        },
    );
    let mut dp_leases = Vec::new();
    for i in 0..3 {
        dp_leases.push(
            eng.acquire(gem_req(&format!("dp_{i}"), "flash", &format!("sdp_{i}")))
                .await
                .expect("DataPlane runtime_max_concurrency=3 must take precedence over CP=1"),
        );
    }
    assert!(
        eng.acquire(gem_req("dp_4", "flash", "sdp_4"))
            .await
            .is_err(),
        "4th acquire must respect DataPlane runtime_max_concurrency=3"
    );
    for l in dp_leases {
        release_ok(&eng, &l.lease_id);
    }
    let live_dp = eng.live_snapshot();
    assert!(
        !live_dp
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:gtel")
            .unwrap()
            .kernel_busy
    );
}

pub(super) async fn gemini_control_plane_shared_quota_and_reset_7d_applies_until_dataplane_reports()
{
    let clock = std::sync::Arc::new(scheduler_core::ManualClock::new(1_700_000_000_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let now = clock.current_ms();
    let day_ms = scheduler_proto::AUTO_WEIGHT_TIER_DAY_MS;

    let mut g_soon = node_cfg("gemini_env:g_soon", "g_soon", 1, 10, 4, 10);
    g_soon.node_type = NodeType::GeminiEnv;
    g_soon.provider = Provider::Google;
    g_soon.protocol = Some(CompactString::const_new("gemini"));
    g_soon.weight_tier_mode = WeightTierMode::Auto7dReset;
    g_soon.auto_weight_tier = Some(1);

    let mut g_far = node_cfg("gemini_env:g_far", "g_far", 1, 10, 4, 10);
    g_far.node_type = NodeType::GeminiEnv;
    g_far.provider = Provider::Google;
    g_far.protocol = Some(CompactString::const_new("gemini"));
    g_far.weight_tier_mode = WeightTierMode::Auto7dReset;
    g_far.auto_weight_tier = Some(1);

    let mut c1 = node_cfg("claude_vm:c1", "c1", 1, 10, 4, 10);
    c1.weight_tier_mode = WeightTierMode::Auto7dReset;
    c1.auto_weight_tier = Some(1);

    let mut x1 = node_cfg("codex_vm:x1", "x1", 1, 10, 4, 10);
    x1.node_type = NodeType::CodexVm;
    x1.provider = Provider::Openai;
    x1.protocol = Some(CompactString::const_new("openai"));
    x1.weight_tier_mode = WeightTierMode::Auto7dReset;
    x1.auto_weight_tier = Some(1);

    let mut m_soon = member("gemini_env:g_soon", "g_soon", MemberRole::Active, 0);
    m_soon.node_type = NodeType::GeminiEnv;
    let mut m_far = member("gemini_env:g_far", "g_far", MemberRole::Active, 1);
    m_far.node_type = NodeType::GeminiEnv;

    let pool = PoolConfig {
        id: CompactString::const_new("pool_gem_auto"),
        slug: CompactString::const_new("pool_gem_auto"),
        name: CompactString::const_new("Pool Gem Auto"),
        main_pool: Some(MainPoolKind::Google),
        provider_scope: ProviderScope::Google,
        queue_wait_ms: 0,
        members: vec![m_soon, m_far],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gem-auto"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![g_soon, g_far, c1, x1],
            ..Default::default()
        },
        ..Default::default()
    });
    eng.set_dataplane_owned_node_types(&[
        NodeType::GeminiEnv,
        NodeType::ClaudeVm,
        NodeType::CodexVm,
    ]);

    let reset_soon = now + 12 * 3_600_000; // <1d remaining -> auto tier 7
    let reset_far = now + 5 * day_ms + 3_600_000; // 5d remaining -> auto tier 2
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:g_soon"),
                    quota_util_5h_pct: Some(15.0),
                    quota_util_7d_pct: Some(25.0),
                    quota_reset_7d_at_ms: Some(Some(reset_soon)),
                    ..Default::default()
                },
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:g_far"),
                    quota_util_5h_pct: Some(10.0),
                    quota_util_7d_pct: Some(20.0),
                    quota_reset_7d_at_ms: Some(Some(reset_far)),
                    ..Default::default()
                },
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("claude_vm:c1"),
                    quota_util_5h_pct: Some(33.0),
                    quota_util_7d_pct: Some(44.0),
                    quota_reset_7d_at_ms: Some(Some(reset_soon)),
                    ..Default::default()
                },
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("codex_vm:x1"),
                    quota_util_5h_pct: Some(35.0),
                    quota_util_7d_pct: Some(45.0),
                    quota_reset_7d_at_ms: Some(Some(reset_soon)),
                    ..Default::default()
                },
            ],
        },
    );

    let snap = eng.live_snapshot();
    let n_soon = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g_soon")
        .unwrap();
    let n_far = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g_far")
        .unwrap();
    let n_claude = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:c1")
        .unwrap();
    let n_codex = snap
        .nodes
        .iter()
        .find(|n| n.node_key == "codex_vm:x1")
        .unwrap();

    assert!((n_soon.quota_util_5h_pct - 15.0).abs() < 0.01);
    assert!((n_soon.quota_util_7d_pct - 25.0).abs() < 0.01);
    assert_eq!(n_soon.quota_reset_7d_at_ms, Some(reset_soon));
    assert_eq!(n_soon.weight_tier, 7);
    assert_eq!(n_far.quota_reset_7d_at_ms, Some(reset_far));
    assert_eq!(n_far.weight_tier, 2);

    assert_eq!(n_claude.quota_util_5h_pct, 0.0);
    assert_eq!(n_claude.quota_util_7d_pct, 0.0);
    assert_eq!(n_claude.quota_reset_7d_at_ms, None);
    assert_eq!(n_codex.quota_util_5h_pct, 0.0);
    assert_eq!(n_codex.quota_util_7d_pct, 0.0);
    assert_eq!(n_codex.quota_reset_7d_at_ms, None);

    let mut gem_req = req("gem_auto_1", "pool_gem_auto", "gemini-2.5-pro", "s_auto_1");
    gem_req.model_family = ModelFamily::Gemini;
    gem_req.protocol = CompactString::const_new("gemini");
    gem_req.no_queue = true;
    let lease = eng.acquire(gem_req).await.expect("acquire g_soon");
    assert_eq!(lease.selected_node.node_key.as_str(), "gemini_env:g_soon");
    release_ok(&eng, &lease.lease_id);

    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g_soon"),
                kernel_busy: Some(false),
                ..Default::default()
            }],
        },
    );
    let reset_mid = now + 2 * day_ms + 3_600_000; // 2d remaining -> auto tier 5
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g_soon"),
                quota_util_7d_pct: Some(30.0),
                quota_reset_7d_at_ms: Some(Some(reset_mid)),
                ..Default::default()
            }],
        },
    );
    let snap2 = eng.live_snapshot();
    let n_soon2 = snap2
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g_soon")
        .unwrap();
    assert_eq!(n_soon2.quota_reset_7d_at_ms, Some(reset_mid));
    assert_eq!(n_soon2.weight_tier, 5);

    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g_soon"),
                quota_util_5h_pct: Some(66.0),
                ..Default::default()
            }],
        },
    );
    let reset_3d = now + 3 * day_ms + 3_600_000; // 3d remaining -> auto tier 4
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g_soon"),
                quota_util_5h_pct: Some(12.0),
                quota_util_7d_pct: Some(38.0),
                quota_reset_7d_at_ms: Some(Some(reset_3d)),
                ..Default::default()
            }],
        },
    );
    let snap2b = eng.live_snapshot();
    let n_soon2b = snap2b
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g_soon")
        .unwrap();
    assert!((n_soon2b.quota_util_5h_pct - 66.0).abs() < 0.01);
    assert!((n_soon2b.quota_util_7d_pct - 38.0).abs() < 0.01);
    assert_eq!(n_soon2b.quota_reset_7d_at_ms, Some(reset_3d));
    assert_eq!(n_soon2b.weight_tier, 4);

    let reset_dp = now + 6 * day_ms + 3_600_000; // 6d remaining -> auto tier 1
    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g_soon"),
                quota_util_7d_pct: Some(77.0),
                quota_reset_7d_at_ms: Some(Some(reset_dp)),
                ..Default::default()
            }],
        },
    );
    eng.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:g_soon"),
                quota_util_7d_pct: Some(5.0),
                quota_reset_7d_at_ms: Some(Some(reset_soon)),
                ..Default::default()
            }],
        },
    );
    let snap3 = eng.live_snapshot();
    let n_soon3 = snap3
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g_soon")
        .unwrap();
    assert!((n_soon3.quota_util_7d_pct - 77.0).abs() < 0.01);
    assert_eq!(n_soon3.quota_reset_7d_at_ms, Some(reset_dp));
    assert_eq!(n_soon3.weight_tier, 1);
}

pub(super) async fn gemini_host_quota_exhausted_cools_immediately_persists_and_populates_attempt_cooldown_until()
 {
    let mut config = gemini_health_pool(&["a", "b"])
        .config_snapshot()
        .raw
        .clone();
    config.credential_health.gemini = CredentialHealthMode::Enforce;
    for id in ["a", "b"] {
        config.gemini_turn_bindings.insert(
            format!("gemini_env:{id}").into(),
            GeminiTurnBinding::default(),
        );
    }
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "gem-quota-cd".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    for id in ["a", "b"] {
        eng.observe_health(HealthObserveRequest {
            node_key: format!("gemini_env:{id}").into(),
            source: "model_test".into(),
            http_status: Some(200),
            raw_json: Some(serde_json::json!({"model": "gemini-4-carbon"})),
            ..Default::default()
        });
    }
    let before_ms = eng.now_ms();

    let mut req = gemini_health_req("r1");
    req.model = "gemini-4-carbon".into();
    req.quota_group = Some("carbon".into());
    let first = eng.acquire(req).await.unwrap();
    let cooled_key = first.selected_node.node_key.clone();

    let release = eng.release(ReleaseRequest {
        lease_id: first.lease_id.clone(),
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::QuotaExhausted),
        error_signature: Some("account_quota_exhausted".into()),
        error_message: Some("Individual quota reached".into()),
        retry_after_sec: Some(3_600),
        ..Default::default()
    });
    assert!(release.ok);

    let cd = eng
        .attempt_cooldown_until(&cooled_key, "gemini-4-carbon", None, Some("carbon"))
        .expect("attempt_cooldown_until must be populated immediately");
    assert!(
        cd >= before_ms + 3_595_000 && cd <= before_ms + 3_660_000,
        "expected ~3600s cooldown, got delta={}ms",
        cd.saturating_sub(before_ms)
    );

    let mut req2 = gemini_health_req("r2");
    req2.model = "gemini-4-carbon".into();
    req2.quota_group = Some("carbon".into());
    let second = eng.acquire(req2).await.unwrap();
    assert_ne!(second.selected_node.node_key, cooled_key);

    assert!(
        eng.attempt_cooldown_until(&cooled_key, "gemini-4-neon", None, Some("neon"))
            .is_none()
    );

    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained.penalty_upserts.iter().any(|p| {
            p.node_key == cooled_key
                && p.model_scope.as_str() == "group:carbon"
                && p.reason.as_str() == "quota_exhausted"
                && p.cooldown_until_ms == cd
        }),
        "expected persisted penalty_upsert for group:carbon, got {:?}",
        drained.penalty_upserts
    );
}

pub(super) async fn gemini_host_c_class_stepped_backoff_and_ab_quarantine_skips_recheck() {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let mut config = gemini_health_pool(&["a", "b"])
        .config_snapshot()
        .raw
        .clone();
    config.nodes[0].weight_tier = 9;
    config.nodes[1].weight_tier = 5;
    config
        .gemini_turn_bindings
        .insert("gemini_env:a".into(), GeminiTurnBinding::default());
    config
        .gemini_turn_bindings
        .insert("gemini_env:b".into(), GeminiTurnBinding::default());
    config.pools[0].session_sticky_enabled = true;
    config.pools[0].session_ttl_seconds = 3600;
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "model-test".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    model_result(&eng, 200, "");
    eng.observe_health(HealthObserveRequest {
        node_key: "gemini_env:b".into(),
        source: "model_test".into(),
        http_status: Some(200),
        raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
        ..Default::default()
    });

    let mut prime_req = gemini_health_req("prime");
    prime_req.session_id = "sess_host_c".into();
    let prime = eng.acquire(prime_req).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: prime.lease_id.clone(),
    });
    release_ok(&eng, &prime.lease_id);

    let cases = [
        (
            "gemini_admission_unavailable",
            ErrorClass::KernelBusy,
            503,
            15_000u64,
        ),
        (
            "gemini_submission_uncertain",
            ErrorClass::Server5xx,
            503,
            30_000u64,
        ),
        (
            "gemini_environment_warming",
            ErrorClass::KernelBusy,
            503,
            120_000u64,
        ),
        (
            "gemini_admission_unavailable",
            ErrorClass::KernelBusy,
            503,
            600_000u64,
        ),
    ];
    for (idx, (sig, class, status, expected_dur)) in cases.into_iter().enumerate() {
        let mut r = gemini_health_req(&format!("c_class_{idx}"));
        r.session_id = "sess_host_c".into();
        let lease = eng.acquire(r).await.unwrap();
        assert_eq!(lease.prior_node_key.as_deref(), Some("gemini_env:a"));
        let now = clock.now_ms();
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(class),
            error_signature: Some(sig.to_owned()),
            ..Default::default()
        });
        let (cd_until, _, perm, _) = eng.node_health_snapshot("gemini_env:a");
        assert!(!perm, "C-class {sig} must never permanently ban");
        assert_eq!(eng.transient_ban_snapshot("gemini_env:a").0, 0);
        assert_eq!(
            cd_until,
            now + expected_dur,
            "C-class step {idx} ({sig}) must back off {expected_dur}ms"
        );
        clock.advance_ms(expected_dur + 1);
    }

    let mut ok_req = gemini_health_req("ok_reset");
    ok_req.session_id = "sess_host_c".into();
    let ok_lease = eng.acquire(ok_req).await.unwrap();
    assert_eq!(ok_lease.prior_node_key.as_deref(), Some("gemini_env:a"));
    eng.commit(CommitRequest {
        lease_id: ok_lease.lease_id.clone(),
    });
    release_ok(&eng, &ok_lease.lease_id);
    model_result(&eng, 200, "");
    assert!(eng.gemini_recheck_model("gemini_env:a").is_none());
    clock.advance_ms(1);

    let ban_lease = eng.acquire(gemini_health_req("tos_ban")).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: ban_lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::PermanentBan),
        error_signature: Some("gemini_account_suspended".to_owned()),
        upstream_reason: Some("TOS_VIOLATION".into()),
        ..Default::default()
    });
    assert!(
        eng.gemini_recheck_model("gemini_env:a").is_none(),
        "quarantined GeminiHost node must NOT schedule gemini_recheck"
    );
    let live = eng.live_snapshot();
    assert!(!live.nodes[0].schedulable);
    assert!(live.nodes[0].permanent_unschedulable);
}

pub(super) async fn gemini_host_fleet_breaker_suppresses_quarantine_and_applies_short_transient_cooldown()
 {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let ids = ["n1", "n2", "n3", "n4", "n5", "n6", "n7"];
    let mut config = gemini_health_pool(&ids).config_snapshot().raw.clone();
    for id in ids {
        config.gemini_turn_bindings.insert(
            CompactString::from(format!("gemini_env:{id}")),
            GeminiTurnBinding::default(),
        );
    }
    config.credential_health.gemini = CredentialHealthMode::Enforce;
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "breaker-gem".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    for id in ids {
        eng.observe_health(HealthObserveRequest {
            node_key: format!("gemini_env:{id}").into(),
            source: "model_test".into(),
            http_status: Some(200),
            raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
            ..Default::default()
        });
    }
    clock.advance_ms(100);

    for id in ["n1", "n2", "n3", "n4", "n5", "n6"] {
        let resp = eng.observe_health(HealthObserveRequest {
            node_key: format!("gemini_env:{id}").into(),
            source: "model_test".into(),
            http_status: Some(403),
            upstream_reason: Some("oauth_reauth_required".into()),
            raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
            ..Default::default()
        });
        if id == "n6" {
            assert!(
                resp.breaker_tripped,
                "6th quarantine incident must trip Gemini FleetBreaker"
            );
            assert_eq!(
                resp.accepted, 0,
                "tripping node must be protected from quarantine"
            );
        }
    }

    let mut r = gemini_health_req("n7_tos");
    r.is_admin_diagnostic = true;
    r.pin_node_key = Some("gemini_env:n7".into());
    let lease = eng.acquire(r).await.unwrap();
    assert_eq!(lease.selected_node.node_key, "gemini_env:n7");
    let now = clock.now_ms();
    eng.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::PermanentBan),
        error_signature: Some("gemini_account_suspended".to_owned()),
        upstream_reason: Some("TOS_VIOLATION".into()),
        ..Default::default()
    });
    let (cd_until, _, perm, _) = eng.node_health_snapshot("gemini_env:n7");
    assert!(
        !perm,
        "FleetBreaker must prevent permanent_unschedulable on GeminiHost"
    );
    assert_eq!(
        cd_until,
        now + 15_000,
        "FleetBreaker-suppressed quarantine must downgrade to 15s transient cooldown"
    );
    let n7 = eng
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "gemini_env:n7")
        .unwrap();
    assert!(!n7.permanent_unschedulable);
    assert!(eng.gemini_recheck_model("gemini_env:n7").is_none());
}

pub(super) async fn gemini_host_unbrick_via_credential_replaced_unrest_and_generation_change() {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let mut config = gemini_health_pool(&["a"]).config_snapshot().raw.clone();
    config.gemini_turn_bindings.insert(
        "gemini_env:a".into(),
        GeminiTurnBinding {
            credential_generation: Some("gen-1".to_owned()),
            ..Default::default()
        },
    );
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "unbrick".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config.clone(),
        ..Default::default()
    });
    let model_ok = |cred_gen: &str| {
        eng.observe_health(HealthObserveRequest {
            node_key: "gemini_env:a".into(),
            source: "model_test".into(),
            http_status: Some(200),
            raw_json: Some(serde_json::json!({
                "model": "gemini-2.5-pro",
                "credential_generation": cred_gen
            })),
            ..Default::default()
        });
    };
    model_ok("gen-1");
    clock.advance_ms(100);

    async fn ban_node(eng: &SchedulerEngine, clock: &ManualClock, rid: &str) {
        let lease = eng.acquire(gemini_health_req(rid)).await.unwrap();
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::PermanentBan),
            error_signature: Some("gemini_account_suspended".to_owned()),
            upstream_reason: Some("TOS_VIOLATION".into()),
            ..Default::default()
        });
        clock.advance_ms(100);
        let live = eng.live_snapshot();
        assert!(live.nodes[0].permanent_unschedulable);
        assert!(!live.nodes[0].schedulable);
    }

    ban_node(&eng, &clock, "ban1").await;
    eng.credential_replaced(HealthCredentialReplacedRequest {
        node_key: "gemini_env:a".into(),
        ..Default::default()
    });
    assert!(!eng.live_snapshot().nodes[0].permanent_unschedulable);
    model_ok("gen-1");
    clock.advance_ms(100);
    assert!(eng.live_snapshot().nodes[0].schedulable);

    ban_node(&eng, &clock, "ban2").await;
    eng.unrest(UnrestRequest {
        node_key: "gemini_env:a".into(),
        clear_ban: true,
        ..Default::default()
    });
    clock.advance_ms(100);
    let live2 = eng.live_snapshot();
    assert!(!live2.nodes[0].permanent_unschedulable);
    assert!(
        live2.nodes[0].schedulable,
        "unrest(clear_ban=true) must make GeminiHost schedulable again"
    );

    ban_node(&eng, &clock, "ban3").await;
    let mut config2 = config.clone();
    config2.config_version = 2;
    config2.gemini_turn_bindings.insert(
        "gemini_env:a".into(),
        GeminiTurnBinding {
            credential_generation: Some("gen-2".to_owned()),
            ..Default::default()
        },
    );
    eng.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: config2,
    });
    assert!(
        !eng.live_snapshot().nodes[0].permanent_unschedulable,
        "credential_generation change must clear permanent_unschedulable"
    );
    model_ok("gen-2");
    assert!(eng.live_snapshot().nodes[0].schedulable);
}

#[tokio::test]
async fn gemini_pool_quota_distinguishes_operator_stops_from_recoverable_blocks() {
    const MODEL: &str = "gemini-nano-banana-3";
    const KEY: &str = "gemini_env:a";
    let mut config = gemini_health_pool(&["a", "b", "c", "d"])
        .config_snapshot()
        .raw
        .clone();
    config
        .gemini_turn_bindings
        .insert(KEY.into(), GeminiTurnBinding::default());
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        active_penalties: [("b", 7200), ("c", 3600), ("d", 14400)]
            .map(|(id, sec)| NodePenaltyDto {
                node_key: format!("gemini_env:{id}").into(),
                node_type: NodeType::GeminiEnv,
                node_id: id.into(),
                model_scope: MODEL.into(),
                reason: "quota_exhausted".into(),
                cooldown_until_ms: BAN_T0 + sec * 1000,
                ladder_step: 0,
                permanent: false,
                updated_at_ms: BAN_T0,
                codex_grant: Default::default(),
            })
            .into(),
        ..Default::default()
    });
    let check = async |reason: ExcludeReason, expected: Option<u64>| {
        let req = AcquireRequest {
            model: MODEL.into(),
            no_queue: true,
            ..gemini_health_req("check")
        };
        let result = engine.explain(req).await.unwrap();
        assert_eq!(
            result.error_code,
            Some(ErrorCode::PoolExhausted),
            "{reason:?} {expected:?} {result:?}"
        );
        let entry = result
            .explain
            .excluded
            .iter()
            .find(|e| e.node == KEY)
            .unwrap();
        assert_eq!(entry.reason, reason, "{entry:?}");
        assert_eq!(
            engine.gemini_pool_model_reset(MODEL, &result.explain),
            expected,
            "{entry:?}"
        );
        result.explain
    };
    let update = |telemetry: NodeTelemetryUpdate| {
        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: KEY.into(),
                    ..telemetry
                }],
            },
        );
    };
    check(ExcludeReason::NotSchedulable, None).await;
    model_result(&engine, 200, "");
    update(NodeTelemetryUpdate {
        proxy_ready: Some(false),
        ..Default::default()
    });
    check(ExcludeReason::ProxyNotReady, None).await;
    update(NodeTelemetryUpdate {
        proxy_ready: Some(true),
        crag_license_ok: Some(false),
        ..Default::default()
    });
    check(ExcludeReason::LicenseInvalid, None).await;
    update(NodeTelemetryUpdate {
        crag_license_ok: Some(true),
        active_hours_ok: Some(false),
        ..Default::default()
    });
    check(ExcludeReason::InactiveHours, None).await;
    for (reason, needs_action) in [
        ("ban_suspected", false),
        ("env_not_ready", false),
        ("auth_error", false),
        ("auth_dead", false),
        ("unknown", false),
        ("manual_off", true),
        ("account_banned", true),
        ("verification_required", true),
    ] {
        update(NodeTelemetryUpdate {
            active_hours_ok: Some(true),
            schedulable: Some(false),
            unschedulable_reason: Some(Some(reason.into())),
            ..Default::default()
        });
        let expected = needs_action.then_some(BAN_T0 + 3_600_000);
        let decision = check(ExcludeReason::NotSchedulable, expected).await;
        update(NodeTelemetryUpdate {
            schedulable: Some(true),
            unschedulable_reason: Some(None),
            ..Default::default()
        });
        assert_eq!(engine.gemini_pool_model_reset(MODEL, &decision), None);
    }
    clock.advance_ms(1);
    model_result(&engine, 401, "invalid_grant");
    let mut decision = check(ExcludeReason::NotSchedulable, Some(BAN_T0 + 3_600_000)).await;
    decision.excluded.retain(|entry| entry.node == KEY);
    assert_eq!(engine.gemini_pool_model_reset(MODEL, &decision), None);
}

#[tokio::test]
async fn gemini_model_quota_survives_restart_until_expiry_or_explicit_recovery() {
    const MODEL: &str = "gemini-nano-banana-3";
    const KEY: &str = "gemini_env:a";
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let config = gemini_host().config_snapshot().raw.clone();
    let boot = |active_penalties| {
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        engine.bootstrap(BootstrapRequest {
            controller_epoch: "image-quota".into(),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: config.clone(),
            active_penalties,
            ..Default::default()
        });
        model_result(&engine, 200, "");
        engine
    };
    let image = |id| AcquireRequest {
        model: MODEL.into(),
        no_queue: true,
        ..gemini_health_req(id)
    };
    for seconds in [45, 200268] {
        let engine = boot(vec![]);
        let lease = engine.acquire(image("draw")).await.unwrap();
        let until = clock.now_ms() + seconds * 1000;
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(429),
            error_class: Some(ErrorClass::QuotaExhausted),
            error_signature: Some("gemini_model_quota_exhausted".into()),
            retry_after_sec: Some(seconds),
            ..Default::default()
        });
        assert_eq!(engine.model_cooldown_until_ms(KEY, MODEL), until);
        let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
        assert_eq!(batch.penalty_upserts.len(), 1);
        let restored = boot(batch.penalty_upserts.clone());
        assert_eq!(restored.model_cooldown_until_ms(KEY, MODEL), until);
        let text = restored.acquire(gemini_health_req("text")).await.unwrap();
        release_ok(&restored, &text.lease_id);
        assert!(restored.acquire(image("blocked")).await.is_err());
        let live = restored.live_snapshot();
        assert_eq!(live.nodes[0].model_cooldowns[0].cooldown_until_ms, until);
        let cleared = engine.unrest(UnrestRequest {
            node_key: KEY.into(),
            model_scope: Some(MODEL.into()),
            ..Default::default()
        });
        assert_eq!(cleared.cleared_cooldowns, 1);
        let early = engine.acquire(image("early")).await.unwrap();
        release_ok(&engine, &early.lease_id);
        clock.advance_ms(seconds * 1000);
        let again = restored.acquire(image("after")).await.unwrap();
        release_ok(&restored, &again.lease_id);
    }
}

pub(super) async fn gemini_host_429_529_model_scoped_and_c_class_anti_avalanche_and_no_recheck() {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let mut config = gemini_health_pool(&["a", "b"])
        .config_snapshot()
        .raw
        .clone();
    config.nodes[0].weight_tier = 9;
    config.nodes[1].weight_tier = 5;
    config
        .gemini_turn_bindings
        .insert("gemini_env:a".into(), GeminiTurnBinding::default());
    config
        .gemini_turn_bindings
        .insert("gemini_env:b".into(), GeminiTurnBinding::default());
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "gem-p1-2".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    model_result(&eng, 200, "");
    eng.observe_health(HealthObserveRequest {
        node_key: "gemini_env:b".into(),
        source: "model_test".into(),
        http_status: Some(200),
        raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
        ..Default::default()
    });

    let mut pro_req = gemini_health_req("pro_429");
    pro_req.quota_group = None;
    let lease_pro = eng.acquire(pro_req).await.unwrap();
    assert_eq!(lease_pro.selected_node.node_key, "gemini_env:a");
    eng.release(ReleaseRequest {
        lease_id: lease_pro.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        ..Default::default()
    });
    let (cd_until, _, _, _) = eng.node_health_snapshot("gemini_env:a");
    assert_eq!(
        cd_until, 0,
        "429 on GeminiHost must NOT set node-wide cooldown"
    );
    let mut flash_req = gemini_health_req("flash_ok");
    flash_req.model = CompactString::const_new("gemini-2.5-flash");
    flash_req.quota_group = None;
    let lease_flash = eng.acquire(flash_req).await.unwrap();
    assert_eq!(
        lease_flash.selected_node.node_key, "gemini_env:a",
        "gemini-2.5-flash must still land on higher-tier node a"
    );
    release_ok(&eng, &lease_flash.lease_id);
    model_result(&eng, 200, "");

    for (sig, class, status) in [
        ("first_byte_timeout", ErrorClass::Timeout, 504),
        ("gemini_admission_unavailable", ErrorClass::KernelBusy, 503),
        ("gemini_submission_uncertain", ErrorClass::Server5xx, 503),
        ("gemini_environment_warming", ErrorClass::KernelBusy, 503),
    ] {
        let mut r = gemini_health_req(&format!("c_{sig}"));
        r.is_admin_diagnostic = true;
        r.pin_node_key = Some("gemini_env:a".into());
        let lease = eng.acquire(r).await.unwrap();
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(status),
            error_class: Some(class),
            error_signature: Some(sig.to_owned()),
            ..Default::default()
        });
        assert!(
            eng.gemini_recheck_model("gemini_env:a").is_none(),
            "C-class failure {sig} must NOT set gemini_recheck"
        );
        clock.advance_ms(700_000);
    }

    let clock2 = Arc::new(ManualClock::new(BAN_T0));
    let mut single_cfg = gemini_health_pool(&["a"]).config_snapshot().raw.clone();
    single_cfg
        .gemini_turn_bindings
        .insert("gemini_env:a".into(), GeminiTurnBinding::default());
    let eng_single = SchedulerEngine::with_clock(EngineOptions::default(), clock2.clone());
    eng_single.bootstrap(BootstrapRequest {
        controller_epoch: "single-c".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: single_cfg,
        ..Default::default()
    });
    model_result(&eng_single, 200, "");
    for i in 0..4 {
        let lease = eng_single
            .acquire(gemini_health_req(&format!("single_c_{i}")))
            .await
            .unwrap();
        let now = clock2.now_ms();
        eng_single.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(503),
            error_class: Some(ErrorClass::KernelBusy),
            error_signature: Some("gemini_admission_unavailable".to_owned()),
            ..Default::default()
        });
        let (cd_until, _, _, _) = eng_single.node_health_snapshot("gemini_env:a");
        assert_eq!(
            cd_until,
            now + 15_000,
            "last dispatchable node C-class step {i} must cap at ANTI_AVALANCHE_BREAK_MS (15s)"
        );
        clock2.advance_ms(15_001);
    }
}

pub(super) async fn c_class_soft_failure_skips_quality_penalty_and_probe_one_skips_fb_streak() {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 64, 64);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut g2 = node_cfg("gemini_env:g2", "g2", 5, 10, 64, 64);
    g2.node_type = NodeType::GeminiEnv;
    g2.provider = Provider::Google;
    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let mut m2 = member("gemini_env:g2", "g2", MemberRole::Active, 2);
    m2.node_type = NodeType::GeminiEnv;
    let pool = PoolConfig {
        id: CompactString::const_new("p_p2_5"),
        queue_wait_ms: 0,
        members: vec![m1, m2],
        ..Default::default()
    };
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![g1, g2],
            pools: vec![pool],
            ..Default::default()
        },
        ..Default::default()
    });

    let mut r = req("ok1", "p_p2_5", "gemini-2.5-pro", "s1");
    r.model_family = ModelFamily::Gemini;
    r.protocol = CompactString::const_new("gemini");
    let l1 = eng.acquire(r.clone()).await.unwrap();
    assert_eq!(l1.selected_node.node_key, "gemini_env:g1");
    release_ok(&eng, &l1.lease_id);

    r.request_id = "fb_q".into();
    let l2 = eng.acquire(r.clone()).await.unwrap();
    let q_before = l2.explain.quality.clone().expect("quality seeded by ok1");
    assert_eq!(q_before.samples, 1);
    eng.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Timeout,
        http_status: Some(504),
        error_class: Some(ErrorClass::Timeout),
        error_signature: Some("first_byte_timeout".to_owned()),
        ..Default::default()
    });

    r.request_id = "cool_g1".into();
    let lg1 = eng.acquire(r.clone()).await.unwrap();
    assert_eq!(lg1.selected_node.node_key, "gemini_env:g1");
    let q_after = lg1.explain.quality.clone().expect("quality still present");
    assert_eq!(
        q_after.samples, q_before.samples,
        "C-class soft failure must NOT record a quality failure sample"
    );
    assert_eq!(
        q_after.error_rate_ewma, q_before.error_rate_ewma,
        "C-class soft failure must NOT penalize node error_rate_ewma"
    );
    release_err(&eng, &lg1.lease_id, ErrorClass::RateLimit429, 429, Some(30));
    r.request_id = "cool_g2".into();
    let lg2 = eng.acquire(r.clone()).await.unwrap();
    assert_eq!(lg2.selected_node.node_key, "gemini_env:g2");
    release_err(&eng, &lg2.lease_id, ErrorClass::RateLimit429, 429, Some(60));
    clock.advance_ms(2_000);

    r.request_id = "probe_fb".into();
    let lp = eng.acquire(r).await.unwrap();
    assert_eq!(lp.selected_node.node_key, "gemini_env:g1");
    let (cd_before, _, _, _) = eng.node_health_snapshot("gemini_env:g1");
    eng.release(ReleaseRequest {
        lease_id: lp.lease_id,
        outcome: ReleaseOutcome::Timeout,
        http_status: Some(504),
        error_class: Some(ErrorClass::Timeout),
        error_signature: Some("first_byte_timeout".to_owned()),
        ..Default::default()
    });
    let (cd_after, _, _, _) = eng.node_health_snapshot("gemini_env:g1");
    assert_eq!(
        cd_after, cd_before,
        "probe_one first_byte_timeout must NOT increment streak (still < 2) or add node cooldown"
    );
}

pub(super) async fn gemini_host_ban_suspected_cooldown_cleared_by_observe_health_200() {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let mut config = gemini_health_pool(&["a"]).config_snapshot().raw.clone();
    config
        .gemini_turn_bindings
        .insert("gemini_env:a".into(), GeminiTurnBinding::default());
    config.credential_health.gemini = CredentialHealthMode::Enforce;
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "ban-susp-gem".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    model_result(&eng, 200, "");
    clock.advance_ms(100);

    let lease = eng.acquire(gemini_health_req("r_susp")).await.unwrap();
    let now = clock.now_ms();
    eng.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::AuthError),
        error_signature: Some("ban_suspected".to_owned()),
        ..Default::default()
    });

    let live_susp = eng.live_snapshot();
    let node_susp = &live_susp.nodes[0];
    assert_eq!(
        node_susp.node_cooldown_reason.as_deref(),
        Some("ban_suspected"),
        "SuspectedBan on GeminiHost must set ban_suspected node cooldown"
    );
    assert!(
        node_susp.node_cooldown_until_ms > now,
        "ban_suspected cooldown must be active"
    );
    assert!(!node_susp.schedulable);

    clock.advance_ms(300_001);
    model_result(&eng, 200, "");

    let live_ok = eng.live_snapshot();
    let node_ok = &live_ok.nodes[0];
    assert!(
        node_ok.schedulable,
        "observe_health 200 must restore GeminiHost schedulability"
    );
    assert_eq!(
        node_ok.node_cooldown_until_ms, 0,
        "observe_health 200 must clear ban_suspected node_cooldown_until_ms"
    );
    assert_eq!(
        node_ok.node_cooldown_reason, None,
        "observe_health 200 must clear ban_suspected node_cooldown_reason"
    );
}

pub(super) async fn gemini_host_observe_health_200_recovers_while_fleet_breaker_tripped() {
    let clock = Arc::new(ManualClock::new(BAN_T0));
    let ids = ["n1", "n2", "n3", "n4", "n5", "n6", "n7"];
    let mut config = gemini_health_pool(&ids).config_snapshot().raw.clone();
    for id in ids {
        config.gemini_turn_bindings.insert(
            CompactString::from(format!("gemini_env:{id}")),
            GeminiTurnBinding::default(),
        );
    }
    config.credential_health.gemini = CredentialHealthMode::Enforce;
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "breaker-rec-gem".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: config,
        ..Default::default()
    });
    for id in ids {
        eng.observe_health(HealthObserveRequest {
            node_key: format!("gemini_env:{id}").into(),
            source: "model_test".into(),
            http_status: Some(200),
            raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
            ..Default::default()
        });
    }
    clock.advance_ms(100);

    for id in ["n1", "n2", "n3", "n4", "n5", "n6"] {
        let resp = eng.observe_health(HealthObserveRequest {
            node_key: format!("gemini_env:{id}").into(),
            source: "model_test".into(),
            http_status: Some(403),
            upstream_reason: Some("oauth_reauth_required".into()),
            raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
            ..Default::default()
        });
        if id == "n6" {
            assert!(resp.breaker_tripped);
        }
    }
    let n1_before = eng
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "gemini_env:n1")
        .unwrap();
    assert!(
        !n1_before.schedulable,
        "n1 must be quarantined before recovery"
    );

    clock.advance_ms(100);
    let rec = eng.observe_health(HealthObserveRequest {
        node_key: "gemini_env:n1".into(),
        source: "model_test".into(),
        http_status: Some(200),
        raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
        ..Default::default()
    });
    assert!(rec.accepted > 0, "recovery 200 must be accepted");
    let n1_after = eng
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "gemini_env:n1")
        .unwrap();
    assert!(
        n1_after.schedulable,
        "observe_health 200 must recover GeminiHost even while FleetBreaker is tripped"
    );
}

pub(super) async fn v2_s3_gemini_health_group_429_sets_cold_inspect_and_blocks_acquire() {
    let eng = gemini_host();
    model_result(&eng, 200, "");

    let obs = eng.observe_health(HealthObserveRequest {
        node_key: "gemini_env:a".into(),
        source: "model_test".into(),
        http_status: Some(429),
        quota_scope_kind: Some("quota_group".into()),
        quota_scope_id: Some("gemini".into()),
        raw_json: Some(serde_json::json!({"model": "gemini-2.5-pro"})),
        ..Default::default()
    });
    assert!(obs.accepted > 0, "group-scoped 429 must be accepted");

    let mut blocked_req = gemini_health_req("v2-s3-blocked");
    blocked_req.no_queue = true;
    let err = eng
        .acquire(blocked_req)
        .await
        .expect_err("quota_group 429 in gemini_health.groups must block acquire");
    match err {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain
                    .excluded
                    .iter()
                    .any(|e| e.node == "gemini_env:a" && e.reason == ExcludeReason::QuotaExhausted),
                "expected QuotaExhausted exclusion for gemini_env:a, got: {:?}",
                explain.excluded
            );
        }
        other => panic!("expected PoolExhausted, got: {other:?}"),
    }

    let mut other_group_req = gemini_health_req("v2-s3-other");
    other_group_req.quota_group = Some("3p".into());
    other_group_req.no_queue = true;
    let lease = eng
        .acquire(other_group_req)
        .await
        .expect("unrelated quota_group 3p must stay routable");
    release_ok(&eng, &lease.lease_id);
}
