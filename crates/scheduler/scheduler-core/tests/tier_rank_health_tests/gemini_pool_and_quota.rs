//! Gemini pool alignment with Anthropic SSOT: quota exhaustion scopes, health/403/429/queue durability, transient 429/503/FB timeouts, held seats, 20-concurrency workloads, and dynamic telemetry.

use super::fixtures::{BAN_T0, boot_pool, member, node_cfg, release_err, release_ok, req};
use compact_str::CompactString;
use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn gemini_first_byte_timeouts_never_ban_cool_or_unschedule_the_account() {
    let mut g1 = node_cfg("gemini_env:g1", "g1", 9, 10, 64, 64);
    g1.node_type = NodeType::GeminiEnv;
    g1.provider = Provider::Google;
    let mut m1 = member("gemini_env:g1", "g1", MemberRole::Active, 1);
    m1.node_type = NodeType::GeminiEnv;
    let pool = PoolConfig {
        id: CompactString::const_new("p_gem_fb"),
        queue_wait_ms: 0,
        members: vec![m1],
        ..Default::default()
    };
    let eng = boot_pool(EngineOptions::default(), pool, vec![g1], vec![]);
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

    // Five consecutive first-byte timeouts (the escalation ladder bans at three), both the
    // CRAGGemini `504 first_byte_timeout` and a Server5xx-classed report with the same signature.
    for i in 0..5 {
        let lease = eng
            .acquire(gem_req(&format!("fb_{i}"), &format!("sess_fb_{i}")))
            .await
            .unwrap();
        assert_eq!(lease.selected_node.node_key, "gemini_env:g1", "round {i}");
        eng.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Timeout,
            http_status: Some(504),
            error_class: Some(ErrorClass::Timeout),
            error_signature: Some("first_byte_timeout".to_owned()),
            error_message: Some("native first byte timed out".to_owned()),
            ..Default::default()
        });
        assert_eq!(
            eng.node_health_snapshot("gemini_env:g1"),
            (0, 0, false, 0),
            "first-byte timeout #{i} must not cool, sink or count against the node"
        );
        assert_eq!(
            eng.transient_ban_snapshot("gemini_env:g1").0,
            0,
            "first-byte timeout #{i} must not start the 30s→600s transient ban ladder"
        );
    }
    let live = eng.live_snapshot();
    let g1 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "gemini_env:g1")
        .unwrap();
    assert_eq!(g1.active_model_cooldowns, 0, "no model cooldown either");

    // Still the first pick for new traffic.
    let next = eng
        .acquire(gem_req("fb_next", "sess_fb_next"))
        .await
        .unwrap();
    assert_eq!(next.selected_node.node_key, "gemini_env:g1");
    release_ok(&eng, &next.lease_id);

    // Ordinary pre-commit timeouts keep their staged escalation (3rd one bans the node); each
    // uses its own model so the per-model cooldown does not hide the node.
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

    // 1. Bind session s1 to g1 via an initial successful turn.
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

    // 2. Next turn hits 429 QuotaExhausted (300s cooldown) during switch -> must unbind s1 and return PoolExhausted.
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

    // 3. During the 300s quota_exhausted cooldown, a new request MUST NOT be admitted via probeOne.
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

    // 1. gemini-3.1-pro hits QuotaExhausted -> defaults to `group:gemini` (NOT `*`).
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

    // Node-wide cooldown must remain 0; live snapshot must expose `group:gemini` cooldown.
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

    // Persistence delta must carry `model_scope = "group:gemini"` (>60s).
    let drained = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        drained
            .penalty_upserts
            .iter()
            .any(|p| p.node_key == "gemini_env:g1" && p.model_scope == "group:gemini"),
        "expected persisted penalty for group:gemini, got {:?}",
        drained.penalty_upserts
    );

    // 2. 3P model (`anti-claude-sonnet-4-6`, group `3p`) on the SAME account MUST still route cleanly!
    let l_3p = eng
        .acquire(gem_req("r_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .expect("3p quota group must not be blocked by group:gemini quota_exhausted");
    assert_eq!(l_3p.selected_node.node_key, "gemini_env:g1");
    assert_ne!(l_3p.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &l_3p.lease_id);

    // 3. Another `gemini` model MUST be excluded with QuotaExhausted AND strict_no_probe (no probeOne).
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

    // 4. Argon (`gemini-argon-wtu`) also shares the `group:gemini` bucket and MUST be blocked too.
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

    // 1. A third-party model exhausts the weekly `3p` bucket ("Individual quota reached", ~72h reset).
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

    // 2. No node-wide cooldown: only `group:3p` is cooled, and its long cooldown persists with that scope.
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

    // 3. Gemini and Argon models on the same environment keep routing, without probeOne.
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

    // 4. Other third-party models stay excluded by the same group cooldown.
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

async fn permission_denial(eng: &SchedulerEngine, id: &str, class: ErrorClass, message: &str) {
    let mut req = gemini_health_req(id);
    req.no_queue = true;
    let lease = eng.acquire(req).await.unwrap();
    eng.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(class),
        error_signature: Some("permission_denied".into()),
        error_message: Some(message.into()),
        ..Default::default()
    });
}

#[tokio::test]
async fn request_scoped_403_never_counts_as_an_account_strike() {
    let eng = gemini_host();
    model_result(&eng, 200, "");
    for (id, class, message) in [
        (
            "model",
            ErrorClass::AuthError,
            "Your account is not allowed to use this model.",
        ),
        (
            "param",
            ErrorClass::Client4xx,
            "Parameter max_tokens is not allowed",
        ),
        ("protocol", ErrorClass::RequestProtocol, "Forbidden"),
        ("policy", ErrorClass::Refusal, "Forbidden"),
    ] {
        permission_denial(&eng, id, class, message).await;
    }
    for id in ["first", "second"] {
        permission_denial(&eng, id, ErrorClass::AuthError, "Forbidden").await;
    }
    assert!(eng.live_snapshot().nodes[0].schedulable);
}

#[tokio::test]
async fn gemini_host_third_403_survives_restart_and_recovers_on_retest() {
    let eng = gemini_host();
    model_result(&eng, 200, "");
    permission_denial(&eng, "before", ErrorClass::AuthError, "Forbidden").await;
    let ok = eng.acquire(gemini_health_req("success")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: ok.lease_id.clone(),
    });
    release_ok(&eng, &ok.lease_id);
    for id in ["first", "second", "third"] {
        assert!(eng.live_snapshot().nodes[0].schedulable);
        permission_denial(&eng, id, ErrorClass::Client4xx, "Forbidden").await;
    }
    let live = eng.live_snapshot();
    assert!(!live.nodes[0].schedulable);
    assert_eq!(
        live.nodes[0].unschedulable_reason.as_deref(),
        Some("reauth_required")
    );
    let batch = eng.drain_persistence(DrainRequest::default()).unwrap();
    let restored = gemini_host();
    restored.hydrate_credential_health_states(&batch.credential_health_upserts);
    assert!(!restored.live_snapshot().nodes[0].schedulable);
    let mut blocked = gemini_health_req("blocked");
    blocked.no_queue = true;
    assert!(restored.acquire(blocked).await.is_err());
    model_result(&restored, 200, "");
    let next = restored
        .acquire(gemini_health_req("recovered"))
        .await
        .unwrap();
    release_ok(&restored, &next.lease_id);
    eng.unrest(UnrestRequest {
        node_key: "gemini_env:a".into(),
        clear_ban: true,
        ..Default::default()
    });
    assert!(eng.live_snapshot().nodes[0].schedulable);
}

#[tokio::test]
async fn gemini_host_fleet_breaker_limits_403_quarantine() {
    for ids in [&["a", "b"][..], &["a", "b", "c", "d", "e", "f", "g"]] {
        let mut config = gemini_health_pool(ids).config_snapshot().raw.clone();
        for node in &config.nodes {
            config
                .gemini_turn_bindings
                .insert(node.node_key.clone(), GeminiTurnBinding::default());
        }
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(BootstrapRequest {
            controller_epoch: "model-test".into(),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: config,
            ..Default::default()
        });
        for id in ids {
            let key = format!("gemini_env:{id}");
            engine.observe_health(HealthObserveRequest {
                node_key: key.clone().into(),
                source: "model_test".into(),
                http_status: Some(200),
                raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
                ..Default::default()
            });
            for _ in 0..3 {
                engine.observe_health(HealthObserveRequest {
                    node_key: key.clone().into(),
                    source: "inference".into(),
                    http_status: Some(403),
                    upstream_reason: Some("PERMISSION_DENIED".into()),
                    ..Default::default()
                });
            }
        }
        let live = engine.live_snapshot();
        assert_eq!(
            live.nodes.iter().filter(|n| !n.schedulable).count(),
            5.min(ids.len() - 1)
        );
        assert!(
            engine
                .health_shadow_report()
                .platforms
                .iter()
                .any(|p| p.breaker_tripped)
        );
    }
}

#[tokio::test]
async fn gemini_host_successful_model_test_recovers_only_its_quota_group() {
    let eng = gemini_host();
    model_result(&eng, 200, "");
    let key = "gemini_env:a";
    let lease = eng.acquire(gemini_health_req("quota")).await.unwrap();
    release_err(
        &eng,
        &lease.lease_id,
        ErrorClass::QuotaExhausted,
        429,
        Some(3600),
    );
    let batch = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        batch
            .penalty_upserts
            .iter()
            .any(|p| p.model_scope == "group:gemini")
    );
    let probe = |model: &str, group: &str| {
        eng.observe_health(HealthObserveRequest {
            node_key: key.into(),
            source: "model_test".into(),
            http_status: Some(200),
            quota_scope_kind: Some("quota_group".into()),
            quota_scope_id: Some(group.into()),
            raw_json: Some(serde_json::json!({"model": model})),
            ..Default::default()
        });
    };
    probe("anti-claude-sonnet-4-6", "3p");
    assert!(eng.model_cooldown_until_ms(key, "group:gemini") > eng.now_ms());
    probe("gemini-2.5-pro", "gemini");
    assert_eq!(eng.model_cooldown_until_ms(key, "group:gemini"), 0);
    let batch = eng.drain_persistence(DrainRequest::default()).unwrap();
    assert!(
        batch
            .penalty_deletes
            .iter()
            .any(|p| p.model_scope == "group:gemini")
    );
    let recovered = eng.acquire(gemini_health_req("recovered")).await.unwrap();
    release_ok(&eng, &recovered.lease_id);
}

#[tokio::test]
async fn gemini_host_shorter_quota_failure_still_blocks_probe_one() {
    let eng = gemini_host();
    model_result(&eng, 200, "");
    let first = eng.acquire(gemini_health_req("limited")).await.unwrap();
    release_err(
        &eng,
        &first.lease_id,
        ErrorClass::RateLimit429,
        429,
        Some(90),
    );
    let probe = eng.acquire(gemini_health_req("probe")).await.unwrap();
    assert_eq!(probe.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_err(
        &eng,
        &probe.lease_id,
        ErrorClass::QuotaExhausted,
        429,
        Some(5),
    );
    let live = eng.live_snapshot();
    assert_eq!(live.nodes[0].model_cooldowns[0].reason, "quota_exhausted");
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
    model_result(&eng, 403, "PERMISSION_DENIED");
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
        Some("PERMISSION_DENIED")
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

    // 1. Transient RateLimit429 (90s so persistence delete is also exercised on probe recovery).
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

    // 2. 3P request is unaffected (routes normally, not ProbeOne).
    let l_3p = eng
        .acquire(gem_req("rl_3p", "anti-claude-sonnet-4-6", "3p", "s_3p"))
        .await
        .unwrap();
    assert_ne!(l_3p.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &l_3p.lease_id);

    // 3. Another `gemini` request IS admitted via half-open ProbeOne!
    let probe = eng
        .acquire(gem_req("rl_probe", "gemini-2.5-pro", "gemini", "s2"))
        .await
        .expect("transient rate_limit_429 must allow half-open probeOne");
    assert_eq!(probe.explain.affinity.why, Some(AffinityWhy::ProbeOne));

    // 4. Commit + release clears `group:gemini` cooldown and emits PenaltyDeleteKeyDto!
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

    // 1. Shared Gemini quota at 96% MUST NOT falsely mark GeminiEnv as `quota_exhausted` in /live.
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

    // 2. Idle-first placement applies to GeminiEnv: hold an active session on g2,
    //    then an unbound session must prefer idle g1 over occupied g2. Both accounts get the
    //    same quota headroom first: R6 ranks a new session by headroom before the intra-tier
    //    strategy (idle-first included), so unequal headroom would test R6 instead of idle-first.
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

    // Subsequent requests for ANY model/group (e.g. 3p on same Google account) must be blocked (no probeOne).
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

// ---------------------------------------------------------------------------------------------
// Gemini scheduler alignment with Anthropic SSOT:
// - 20-concurrency capacity survives 5 concurrent transient 503/429 faults with 15+ free seats
// - idle_first dispersion (300s) + continuing_node_keys("gemini")
// - 20-concurrency multi-round mixed workload (zero leaks, zero pool deadlock)
// - ControlPlane dynamic telemetry passthrough until DataPlane natively reports
// ---------------------------------------------------------------------------------------------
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

    // Acquire 5 concurrent leases across the 20-capacity pool.
    let mut leases = Vec::with_capacity(5);
    for i in 0..5 {
        let acq = eng
            .acquire(gem_req(&format!("burst_{i}"), &format!("sess_burst_{i}")))
            .await
            .expect("initial 5 concurrent acquires must succeed");
        leases.push(acq);
    }

    // Fail the 5 requests with the exact production fault mix:
    // 3x CRAGGemini local capacity 503 (KernelBusy), 1x upstream 503 MODEL_CAPACITY_EXHAUSTED
    // (Overloaded529), and 1x transient 429 without Retry-After (RateLimit429 soft sink).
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

    // Zero nodes may enter TransientBan or whole-node cooldown.
    for nk in ["gemini_env:g1", "gemini_env:g2"] {
        let (ban_until, ban_cause, _) = eng.transient_ban_snapshot(nk);
        assert_eq!(ban_until, 0, "{nk} must not enter TransientBan");
        assert_eq!(ban_cause, None, "{nk} must have no TransientBanCause");
        let (node_cd, _, perm, _) = eng.node_health_snapshot(nk);
        assert_eq!(node_cd, 0, "{nk} must not enter whole-node cooldown");
        assert!(!perm, "{nk} must not be permanently unschedulable");
    }

    // Trigger another transient 503 MODEL_CAPACITY_EXHAUSTED on whichever node is still healthy
    // to verify the pool-wide anti-avalanche guard degrades the last remaining healthy node to
    // soft sink (restricted_band = 1) instead of locking the entire pool to 0 dispatchable nodes.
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

    // Exact "20 capacity (4x5), 5 concurrent transient faults -> 15 concurrent requests succeed"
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

    // Genuine QuotaExhausted AND RateLimit429 with explicit Retry-After: 30 MUST still cool hard.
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

    // 1. Session S1 acquires, commits, and completes turn 1 on the first node.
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

    // 2. Unbound new Session S2 arrives within 300s -> idle_first disperses to the OTHER idle node!
    let s2_t1 = eng.acquire(gem_req("s2_t1", "sess_gem_2")).await.unwrap();
    assert_ne!(
        s2_t1.selected_node.node_key, home_node,
        "idle_first must disperse new Gemini session to idle account instead of piling onto the recent home"
    );
    eng.commit(CommitRequest {
        lease_id: s2_t1.lease_id.clone(),
    });
    release_ok(&eng, &s2_t1.lease_id);

    // 3. Session S1 turn 2 sticks back to its original home node via its sticky binding.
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
            // 10% (2/20) 503 queue_full, 5% (1/20) transient 429, 85% (17/20) OK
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
        // Earlier in-flight successes must not erase a newly inferred group
        // cooldown. All 20 seats are available again when that deadline passes.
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
    // Mirror production: Gemini is marked dataplane-owned, yet DataPlane has not yet reported
    // runtime_max_concurrency / kernel_busy / model_group_quotas.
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

    // 1. CP `model_group_quotas` (`pro` exhausted) blocks `pro` requests!
    assert!(
        eng.acquire(gem_req("tel_pro", "pro", "s_pro"))
            .await
            .is_err(),
        "CP-reported exhausted pro model_group_quotas must be honored"
    );

    // 2. CP `runtime_max_concurrency = 2` caps effective concurrency to 2 (down from config 10)!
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

    // 3. CP `kernel_busy = true` is persisted in node telemetry state.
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

    // 4. Once DataPlane reports `runtime_max_concurrency = 3` and `kernel_busy = false`,
    //    subsequent ControlPlane writes must NOT clobber DataPlane's fresher values.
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
    // Mirror production: GeminiEnv, ClaudeVm, and CodexVm are all dataplane-owned.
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

    // 1. GeminiEnv accepts ControlPlane shared quota + quota_reset_7d_at_ms & drives auto tier.
    assert!((n_soon.quota_util_5h_pct - 15.0).abs() < 0.01);
    assert!((n_soon.quota_util_7d_pct - 25.0).abs() < 0.01);
    assert_eq!(n_soon.quota_reset_7d_at_ms, Some(reset_soon));
    assert_eq!(n_soon.weight_tier, 7);
    assert_eq!(n_far.quota_reset_7d_at_ms, Some(reset_far));
    assert_eq!(n_far.weight_tier, 2);

    // 2. ClaudeVm and CodexVm keep DataPlane-only authority (CP shared quota dropped).
    assert_eq!(n_claude.quota_util_5h_pct, 0.0);
    assert_eq!(n_claude.quota_util_7d_pct, 0.0);
    assert_eq!(n_claude.quota_reset_7d_at_ms, None);
    assert_eq!(n_codex.quota_util_5h_pct, 0.0);
    assert_eq!(n_codex.quota_util_7d_pct, 0.0);
    assert_eq!(n_codex.quota_reset_7d_at_ms, None);

    // 3. Admission selects g_soon (live tier 7) over g_far (live tier 2).
    let mut gem_req = req("gem_auto_1", "pool_gem_auto", "gemini-2.5-pro", "s_auto_1");
    gem_req.model_family = ModelFamily::Gemini;
    gem_req.protocol = CompactString::const_new("gemini");
    gem_req.no_queue = true;
    let lease = eng.acquire(gem_req).await.expect("acquire g_soon");
    assert_eq!(lease.selected_node.node_key.as_str(), "gemini_env:g_soon");
    release_ok(&eng, &lease.lease_id);

    // 4. Non-quota DataPlane updates (e.g. kernel_busy) do NOT lock out CP shared quota updates.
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

    // 4b. A 5h-only DataPlane update locks 5h against CP overwrite while still allowing CP 7d /
    //     quota_reset_7d_at_ms updates until DataPlane reports 7d.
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

    // 5. Once DataPlane reports 7d shared quota on GeminiEnv, subsequent CP 7d updates cannot clobber it.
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
