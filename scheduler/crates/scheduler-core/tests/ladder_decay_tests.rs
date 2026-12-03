//! Cooldown ladder decay, escalation guards, request-scoped faults and poison detection on
//! nodes that were already failing.

use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;

fn node_cfg(key: &str, id: &str, node_type: NodeType, tier: u16) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: CompactString::from(key),
        node_type,
        node_id: CompactString::from(id),
        provider: if node_type == NodeType::GeminiEnv {
            Provider::Google
        } else {
            Provider::Anthropic
        },
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            max_sessions: 4,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
    }
}

fn member(key: &str, id: &str, node_type: NodeType, order: i32) -> PoolMemberConfig {
    PoolMemberConfig {
        node_key: CompactString::from(key),
        node_type,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        member_order: order,
    }
}

fn req(req_id: &str, model: &str, sid: &str) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(req_id),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::const_new("p1"),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("k1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::const_new("p1")),
            allowed_pool_ids: vec![CompactString::const_new("p1")],
            ..Default::default()
        },
        model: CompactString::from(model),
        model_family: ModelFamily::Claude,
        protocol: CompactString::const_new("anthropic"),
        machine_id: None,
        session_id: CompactString::from(sid),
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
    }
}

fn boot(
    nodes: Vec<(&str, &str)>,
    node_type: NodeType,
    penalties: Vec<NodePenaltyDto>,
) -> Arc<SchedulerEngine> {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 0,
        members: nodes
            .iter()
            .enumerate()
            .map(|(i, (k, id))| member(k, id, node_type, i as i32 + 1))
            .collect(),
        ..Default::default()
    };
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: nodes
                .iter()
                .enumerate()
                .map(|(i, (k, id))| node_cfg(k, id, node_type, 9 - i as u16))
                .collect(),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: penalties,
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
    });
    eng
}

fn release(
    eng: &SchedulerEngine,
    lid: &str,
    outcome: ReleaseOutcome,
    status: u16,
    class: ErrorClass,
    retry_after_sec: Option<u64>,
    fault_scope: FaultScope,
) {
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lid),
        outcome,
        http_status: Some(status),
        error_class: Some(class),
        error_signature: None,
        error_message: Some("boom".to_owned()),
        retry_after_sec,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        fault_scope,
    });
}

fn fail_500(eng: &SchedulerEngine, lid: &str) {
    release(
        eng,
        lid,
        ReleaseOutcome::Error,
        500,
        ErrorClass::Server5xx,
        None,
        FaultScope::Node,
    );
}

fn release_ok(eng: &SchedulerEngine, lid: &str) {
    eng.commit(CommitRequest {
        lease_id: CompactString::from(lid),
    });
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lid),
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        fault_scope: FaultScope::Node,
    });
}

/// Remaining cooldown in ms (0 when not cooling).
fn remaining(eng: &SchedulerEngine, key: &str) -> u64 {
    eng.node_ladder_snapshot(key)
        .0
        .saturating_sub(scheduler_core::now_ms())
}

const N1: &str = "claude_vm:n1";

#[tokio::test]
async fn success_after_failure_resets_the_node_ladder() {
    let eng = boot(vec![(N1, "n1")], NodeType::ClaudeVm, vec![]);

    let r = eng.acquire(req("r1", "m", "s1")).await.unwrap();
    fail_500(&eng, &r.lease_id);
    assert!(remaining(&eng, N1) <= 30_000);
    eng.expire_node_cooldown_for_test(N1);

    let r = eng.acquire(req("r2", "m", "s2")).await.unwrap();
    fail_500(&eng, &r.lease_id);
    let left = remaining(&eng, N1);
    assert!(
        left > 30_000 && left <= 60_000,
        "2nd fresh failure climbs to 60s (left={left})"
    );
    assert_eq!(eng.node_ladder_snapshot(N1).1, 2);
    eng.expire_node_cooldown_for_test(N1);

    // A regular (non-probe) success on a lease acquired after the failure proves the node healthy.
    let r = eng.acquire(req("r3", "m", "s3")).await.unwrap();
    assert_ne!(r.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    release_ok(&eng, &r.lease_id);
    assert_eq!(eng.node_ladder_snapshot(N1).1, 0);

    let r = eng.acquire(req("r4", "m", "s4")).await.unwrap();
    fail_500(&eng, &r.lease_id);
    let left = remaining(&eng, N1);
    assert!(
        left <= 30_000,
        "isolated failure after recovery starts at 30s (left={left})"
    );
}

#[tokio::test]
async fn success_on_a_lease_acquired_before_the_failure_keeps_the_ladder() {
    let eng = boot(vec![(N1, "n1")], NodeType::ClaudeVm, vec![]);

    let long = eng.acquire(req("long", "m", "s-long")).await.unwrap();
    let r = eng.acquire(req("r1", "m", "s1")).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    fail_500(&eng, &r.lease_id);
    assert_eq!(eng.node_ladder_snapshot(N1).1, 1);

    // The in-flight request that started before the failure finishing OK is not new evidence.
    release_ok(&eng, &long.lease_id);
    assert_eq!(eng.node_ladder_snapshot(N1).1, 1);
}

#[tokio::test]
async fn repeated_failures_of_the_same_session_do_not_climb_the_ladder() {
    let eng = boot(vec![(N1, "n1")], NodeType::ClaudeVm, vec![]);

    for i in 0..4 {
        let r = eng
            .acquire(req(&format!("big{i}"), "m", "s-big"))
            .await
            .unwrap();
        fail_500(&eng, &r.lease_id);
        assert_eq!(
            eng.node_ladder_snapshot(N1).1,
            1,
            "same session stays on step 1"
        );
        assert!(remaining(&eng, N1) <= 30_000);
        eng.expire_node_cooldown_for_test(N1);
    }

    // A different session failing is fresh evidence and climbs.
    let r = eng.acquire(req("other", "m", "s-other")).await.unwrap();
    fail_500(&eng, &r.lease_id);
    assert_eq!(eng.node_ladder_snapshot(N1).1, 2);
    let left = remaining(&eng, N1);
    assert!(left > 30_000 && left <= 60_000, "left={left}");
}

#[tokio::test]
async fn short_retry_after_never_climbs_the_ladder() {
    let eng = boot(vec![(N1, "n1")], NodeType::ClaudeVm, vec![]);

    for i in 0..3 {
        let r = eng
            .acquire(req(&format!("busy{i}"), "m", &format!("s{i}")))
            .await
            .unwrap();
        release(
            &eng,
            &r.lease_id,
            ReleaseOutcome::Error,
            503,
            ErrorClass::Server5xx,
            Some(2),
            FaultScope::Node,
        );
        assert!(remaining(&eng, N1) <= 2_000);
        assert_eq!(eng.node_ladder_snapshot(N1).1, 0);
        eng.expire_node_cooldown_for_test(N1);
    }

    let r = eng.acquire(req("real", "m", "s-real")).await.unwrap();
    fail_500(&eng, &r.lease_id);
    assert!(
        remaining(&eng, N1) <= 30_000,
        "first real failure still starts at 30s"
    );
}

#[tokio::test]
async fn ladder_restarts_after_an_idle_period_including_hydrated_penalties() {
    let now = scheduler_core::now_ms();
    let eng = boot(
        vec![(N1, "n1")],
        NodeType::ClaudeVm,
        vec![NodePenaltyDto {
            node_key: CompactString::const_new(N1),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("n1"),
            model_scope: CompactString::const_new("*"),
            reason: CompactString::const_new("http_504"),
            cooldown_until_ms: now + 60_000,
            ladder_step: 4,
            permanent: false,
            updated_at_ms: now - 20 * 60_000,
        }],
    );
    assert_eq!(eng.node_ladder_snapshot(N1).1, 4);
    eng.expire_node_cooldown_for_test(N1);

    let r = eng.acquire(req("r1", "m", "s1")).await.unwrap();
    fail_500(&eng, &r.lease_id);
    let left = remaining(&eng, N1);
    assert!(
        left <= 30_000,
        "15+ min without failures restarts at 30s, not 600s (left={left})"
    );
}

#[tokio::test]
async fn request_scoped_failures_never_cool_or_unbind() {
    let eng = boot(vec![(N1, "n1")], NodeType::ClaudeVm, vec![]);

    let r = eng.acquire(req("r0", "m", "s1")).await.unwrap();
    release_ok(&eng, &r.lease_id);
    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 1);

    // Explicit fault_scope=request on a timeout.
    let r = eng.acquire(req("r1", "m", "s1")).await.unwrap();
    release(
        &eng,
        &r.lease_id,
        ReleaseOutcome::Timeout,
        504,
        ErrorClass::Timeout,
        None,
        FaultScope::Request,
    );
    // Compatibility encoding sent by gateways: 408 + client4xx.
    let r = eng.acquire(req("r2", "m", "s1")).await.unwrap();
    release(
        &eng,
        &r.lease_id,
        ReleaseOutcome::Error,
        408,
        ErrorClass::Client4xx,
        None,
        FaultScope::Request,
    );

    let (cd, sink, perm, fails) = eng.node_health_snapshot(N1);
    assert_eq!((cd, sink, perm, fails), (0, 0, false, 0));
    assert_eq!(eng.node_ladder_snapshot(N1).1, 0);
    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 1);
}

#[tokio::test]
async fn gemini_node_timeout_unbinds_the_session_but_claude_timeout_keeps_it() {
    for (node_type, key, expect_sticks) in [
        (NodeType::GeminiEnv, "gemini_env:g1", 0usize),
        (NodeType::ClaudeVm, "claude_vm:c1", 1usize),
    ] {
        let id = key.split(':').nth(1).unwrap();
        let eng = boot(vec![(key, id)], node_type, vec![]);
        let r = eng.acquire(req("r0", "m", "s1")).await.unwrap();
        release_ok(&eng, &r.lease_id);
        assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 1);

        let r = eng.acquire(req("r1", "m", "s1")).await.unwrap();
        release(
            &eng,
            &r.lease_id,
            ReleaseOutcome::Timeout,
            504,
            ErrorClass::Timeout,
            None,
            FaultScope::Node,
        );
        assert!(
            eng.node_health_snapshot(key).0 > 0,
            "{key} cools on a node timeout"
        );
        assert_eq!(
            eng.query_sticky(&StickyQuery::default()).total,
            expect_sticks,
            "{key} sticky after timeout"
        );
    }
}

fn switch_failure(status: u16, class: ErrorClass) -> FailureReport {
    FailureReport {
        http_status: status,
        error_class: class,
        error_signature: Some("gemini_inference_timeout".to_owned()),
        error_message: None,
        retry_after_sec: None,
        quota_headers: None,
        fault_scope: FaultScope::Node,
    }
}

#[tokio::test]
async fn poison_counts_a_node_that_was_already_failing() {
    let n2 = "claude_vm:n2";
    let eng = boot(vec![(N1, "n1"), (n2, "n2")], NodeType::ClaudeVm, vec![]);
    // Provider recently healthy + n1 already has a failure on record (cooldown expired).
    let ok = eng.acquire(req("warm", "m", "s-warm")).await.unwrap();
    release_ok(&eng, &ok.lease_id);
    let r = eng.acquire(req("prior", "m", "s-prior")).await.unwrap();
    assert_eq!(r.selected_node.node_key, N1);
    fail_500(&eng, &r.lease_id);
    eng.expire_node_cooldown_for_test(N1);
    let n1_step_before = eng.node_ladder_snapshot(N1).1;

    let a1 = eng.acquire(req("poison", "m", "s-big")).await.unwrap();
    assert_eq!(a1.selected_node.node_key, N1);
    let mut next = req("poison", "m", "s-big");
    next.attempt_no = 2;
    let a2 = eng
        .switch(SwitchRequest {
            release_lease_id: a1.lease_id,
            failure: switch_failure(504, ErrorClass::Timeout),
            next_attempt: next,
        })
        .await
        .unwrap();
    assert_eq!(a2.selected_node.node_key, n2);
    let mut next = req("poison", "m", "s-big");
    next.attempt_no = 3;
    let err = eng
        .switch(SwitchRequest {
            release_lease_id: a2.lease_id,
            failure: switch_failure(504, ErrorClass::Timeout),
            next_attempt: next,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), ErrorCode::PoisonAbort);
    // Each node is restored to its own pre-request state.
    assert_eq!(eng.node_ladder_snapshot(N1), (0, n1_step_before));
    assert_eq!(eng.node_health_snapshot(n2).0, 0);
}

#[tokio::test]
async fn poison_needs_at_least_one_previously_healthy_node() {
    let n2 = "claude_vm:n2";
    let eng = boot(vec![(N1, "n1"), (n2, "n2")], NodeType::ClaudeVm, vec![]);
    let ok = eng.acquire(req("warm", "m", "s-warm")).await.unwrap();
    release_ok(&eng, &ok.lease_id);
    // Both nodes already failing (outage-like): identical errors are not poison.
    for (i, key) in [N1, n2].iter().enumerate() {
        let mut r = req(&format!("prior{i}"), "m", &format!("s-prior{i}"));
        r.pin_node_key = None;
        r.exclude_nodes = [N1, n2]
            .iter()
            .filter(|k| *k != key)
            .map(|k| CompactString::from(*k))
            .collect();
        let l = eng.acquire(r).await.unwrap();
        assert_eq!(l.selected_node.node_key, *key);
        fail_500(&eng, &l.lease_id);
        eng.expire_node_cooldown_for_test(key);
    }

    let a1 = eng.acquire(req("p", "m", "s-big")).await.unwrap();
    let mut next = req("p", "m", "s-big");
    next.attempt_no = 2;
    let a2 = eng
        .switch(SwitchRequest {
            release_lease_id: a1.lease_id,
            failure: switch_failure(504, ErrorClass::Timeout),
            next_attempt: next,
        })
        .await
        .unwrap();
    let mut next = req("p", "m", "s-big");
    next.attempt_no = 3;
    let res = eng
        .switch(SwitchRequest {
            release_lease_id: a2.lease_id,
            failure: switch_failure(504, ErrorClass::Timeout),
            next_attempt: next,
        })
        .await;
    assert!(
        !matches!(&res, Err(e) if e.code() == ErrorCode::PoisonAbort),
        "no previously healthy node -> no poison abort"
    );
}
