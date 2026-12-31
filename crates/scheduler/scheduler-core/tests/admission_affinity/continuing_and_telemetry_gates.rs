use super::fixtures::*;
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

fn two_node_engine() -> SchedulerEngine {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    9,
                    4,
                    4,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    7,
                    4,
                    4,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    eng
}

async fn model_gate_borrow_then_next_turn(keep_pin: bool) -> String {
    let eng = two_node_engine();
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    let mut gated = base_req(
        "r2",
        "pool_1",
        "claude-fable-5",
        ModelFamily::Claude,
        "s1",
        Some("m1"),
    );
    gated.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    gated.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    gated.keep_pin_on_model_gate = keep_pin;
    let r2 = eng.acquire(gated).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);

    let r3 = eng
        .acquire(base_req(
            "r3",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            Some("m1"),
        ))
        .await
        .unwrap();
    release_ok(&eng, &r3.lease_id);
    r3.selected_node.node_key.to_string()
}

async fn continuing_only_case(update: NodeTelemetryUpdate, reason: ExcludeReason) {
    let eng = two_node_engine();
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![update],
    });

    let r2 = eng
        .acquire(base_req(
            "r2",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        r2.selected_node.node_key, "claude_vm:vm1",
        "pinned conversation stays"
    );
    release_ok(&eng, &r2.lease_id);

    let mut sub = base_req(
        "r3",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1-sub",
        None,
    );
    sub.parent_session_id = Some(CompactString::const_new("s1"));
    let r3 = eng.acquire(sub).await.unwrap();
    assert_eq!(
        r3.selected_node.node_key, "claude_vm:vm1",
        "subagent follows parent"
    );
    release_ok(&eng, &r3.lease_id);

    let r4 = eng
        .acquire(base_req(
            "r4",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        r4.selected_node.node_key, "claude_vm:vm2",
        "new conversation goes elsewhere"
    );
    assert!(
        r4.explain
            .excluded
            .iter()
            .any(|e| e.reason == reason && e.node == "claude_vm:vm1")
    );
}

pub(crate) async fn keep_pin_on_model_gate_borrows_without_moving_session_pin() {
    assert_eq!(
        model_gate_borrow_then_next_turn(true).await,
        "claude_vm:vm1"
    );
}

pub(crate) async fn keep_pin_on_model_gate_off_lets_pin_follow_the_spill() {
    assert_eq!(
        model_gate_borrow_then_next_turn(false).await,
        "claude_vm:vm2"
    );
}

pub(crate) async fn keep_pin_on_model_gate_does_not_cover_scope_filtering() {
    let eng = two_node_engine();
    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);
    let mut scoped = base_req(
        "r2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1",
        None,
    );
    scoped.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    scoped.keep_pin_on_model_gate = true;
    let r2 = eng.acquire(scoped).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);
    let r3 = eng
        .acquire(base_req(
            "r3",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:vm2");
}

pub(crate) async fn ephemeral_summary_and_probe_follow_session_pin_without_sticking() {
    let eng = two_node_engine();
    let mut first = base_req(
        "r1",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1",
        None,
    );
    first.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let r1 = eng.acquire(first).await.unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    let mut summary = base_req(
        "r2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "sum-1",
        None,
    );
    summary.is_ephemeral_probe = true;
    summary.parent_session_id = Some(CompactString::const_new("s1"));
    let r2 = eng.acquire(summary).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        r2.explain.affinity.why,
        Some(AffinityWhy::EphemeralFollowSession)
    );
    assert!(
        !r2.stood_in,
        "EphemeralFollowSession on normal pinned slot must not set stood_in=true"
    );
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);

    let mut probe = base_req(
        "r3",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s1",
        None,
    );
    probe.is_ephemeral_probe = true;
    let r3 = eng.acquire(probe).await.unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:vm2");
    assert!(
        !r3.stood_in,
        "auxiliary/ephemeral probe following own pinned slot must keep stood_in=false"
    );
    release_ok(&eng, &r3.lease_id);

    let r4 = eng
        .acquire(base_req(
            "r4",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "sum-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r4.selected_node.node_key, "claude_vm:vm1");
}

pub(crate) async fn quota_guard_band_keeps_pinned_conversations_and_refuses_new_ones() {
    continuing_only_case(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            new_sessions_blocked: Some(true),
            ..Default::default()
        },
        ExcludeReason::NewSessionBlocked,
    )
    .await;
}

pub(crate) async fn new_sessions_blocked_excludes_ephemeral_probe_and_honors_continuing_node_keys()
{
    let eng = two_node_engine();
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm1"),
                new_sessions_blocked: Some(true),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:vm2"),
                new_sessions_blocked: Some(true),
                ..Default::default()
            },
        ],
    });

    let mut probe = base_req(
        "r_probe_blocked",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_probe_new",
        None,
    );
    probe.is_ephemeral_probe = true;
    let err = eng.acquire(probe).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    match err {
        ScheduleError::PoolExhausted { explain, .. } => {
            assert!(
                explain
                    .excluded
                    .iter()
                    .any(|e| e.node == "claude_vm:vm1"
                        && e.reason == ExcludeReason::NewSessionBlocked)
            );
            assert!(
                explain
                    .excluded
                    .iter()
                    .any(|e| e.node == "claude_vm:vm2"
                        && e.reason == ExcludeReason::NewSessionBlocked)
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let mut resume = base_req(
        "r_resume_xday",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_old_committed",
        None,
    );
    resume.continuing_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let ok = eng.acquire(resume).await.unwrap();
    assert_eq!(ok.selected_node.node_key, "claude_vm:vm2");
    release_ok(&eng, &ok.lease_id);
}

pub(crate) async fn host_memory_pressure_keeps_pinned_conversations_and_refuses_new_ones() {
    continuing_only_case(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            host_memory_pressure: Some(true),
            ..Default::default()
        },
        ExcludeReason::MemoryPressure,
    )
    .await;
}

pub(crate) async fn live_snapshot_reflects_inflight_sessions_cooldowns_queue_depth_and_readonly_swrr()
 {
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                queue_wait_ms: 400,
                queue_max: 10,
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    8,
                    1,
                    2,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    8,
                    1,
                    2,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let s1 = eng.live_snapshot();
    let s2 = eng.live_snapshot();
    let r1: Vec<_> = s1.pools[0]
        .ranked_nodes
        .iter()
        .map(|n| (n.node_key.clone(), n.rank))
        .collect();
    let r2: Vec<_> = s2.pools[0]
        .ranked_nodes
        .iter()
        .map(|n| (n.node_key.clone(), n.rank))
        .collect();
    assert_eq!(r1, r2);
    assert_eq!(r1[0].1, Some(0));
    assert_eq!(r1[1].1, Some(1));

    let l1 = eng
        .acquire(base_req(
            "req-1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "sess-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(l1.selected_node.node_key, "claude_vm:vm1");

    let l2 = eng
        .acquire(base_req(
            "req-2",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "sess-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(l2.selected_node.node_key, "claude_vm:vm2");
    eng.release(ReleaseRequest {
        lease_id: l2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(502),
        error_class: Some(ErrorClass::Server5xx),
        error_signature: None,
        error_message: Some("upstream_502".to_owned()),
        retry_after_sec: Some(15),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let eng_wait = Arc::clone(&eng);
    let waiter = tokio::spawn(async move {
        eng_wait
            .acquire(base_req(
                "req-wait",
                "pool_1",
                "claude-opus-4-6",
                ModelFamily::Claude,
                "sess-3",
                None,
            ))
            .await
    });
    tokio::time::sleep(Duration::from_millis(25)).await;

    let live = eng.live_snapshot();
    assert!(live.ok);
    assert_eq!(live.global_queue_depth, 1);
    let pool = live.pools.iter().find(|p| p.pool_id == "pool_1").unwrap();
    assert_eq!(pool.queue_depth, 1);

    let vm1 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap();
    assert_eq!(vm1.in_flight, 1);
    assert_eq!(vm1.active_sessions, 1);
    assert_eq!(vm1.sessions.len(), 1);
    assert_eq!(vm1.sessions[0].session_id, "sess-1");
    assert_eq!(vm1.sessions[0].inflight, 1);
    assert!(vm1.sessions[0].is_primary);

    let vm2 = live
        .nodes
        .iter()
        .find(|n| n.node_key == "claude_vm:vm2")
        .unwrap();
    assert!(vm2.cooldown_left_ms > 0);
    assert_eq!(vm2.consecutive_failures, 1);

    let vm1_rank = pool
        .ranked_nodes
        .iter()
        .find(|r| r.node_key == "claude_vm:vm1")
        .unwrap();
    assert_eq!(
        vm1_rank.availability_state,
        PoolAvailabilityState::Available
    );
    assert!(vm1_rank.restricted);
    assert_eq!(
        vm1_rank.restrict_reasons,
        vec![RestrictReason::ConcurrencyFull]
    );
    assert_eq!(vm1_rank.rank, Some(0));
    assert_eq!(vm1_rank.exclude_reason, None);

    let vm2_rank = pool
        .ranked_nodes
        .iter()
        .find(|r| r.node_key == "claude_vm:vm2")
        .unwrap();
    assert_eq!(
        vm2_rank.availability_state,
        PoolAvailabilityState::Unavailable
    );
    assert!(!vm2_rank.restricted);
    assert_eq!(
        vm2_rank.unavailable_reasons,
        vec![UnavailableReason::HardFaultCooldown]
    );
    assert_eq!(vm2_rank.rank, None);
    assert_eq!(vm2_rank.exclude_reason.as_deref(), Some("cooldown"));

    release_ok(&eng, &l1.lease_id);
    let l3 = waiter.await.unwrap().unwrap();
    release_ok(&eng, &l3.lease_id);
}

pub(crate) async fn session_affinity_first_false_preserves_pin_after_stood_in_spill() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
                members: vec![
                    member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 1),
                    member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                    8,
                    1,
                    1,
                ),
                node_cfg(
                    "claude_vm:vm2",
                    NodeType::ClaudeVm,
                    "vm2",
                    Provider::Anthropic,
                    8,
                    2,
                    2,
                ),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let r1 = eng
        .acquire(base_req(
            "r1",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);

    let mut hold_req = base_req(
        "r-hold",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    hold_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let holder = eng.acquire(hold_req).await.unwrap();
    assert_eq!(holder.selected_node.node_key, "claude_vm:vm1");

    let mut spill_req = base_req(
        "r2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-home",
        None,
    );
    spill_req.session_affinity_first = false;
    let r2 = eng.acquire(spill_req).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm2");
    assert!(r2.stood_in);
    eng.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });
    release_ok(&eng, &r2.lease_id);
    release_ok(&eng, &holder.lease_id);

    let r3 = eng
        .acquire(base_req(
            "r3",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &r3.lease_id);

    let mut home2_req = base_req(
        "r1b",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-home-2",
        None,
    );
    home2_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm2")];
    let r1b = eng.acquire(home2_req).await.unwrap();
    assert_eq!(r1b.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: r1b.lease_id.clone(),
    });
    release_ok(&eng, &r1b.lease_id);
    let mut hold2_req = base_req(
        "r-hold-2",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-other",
        None,
    );
    hold2_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let holder2 = eng.acquire(hold2_req).await.unwrap();
    assert_eq!(holder2.selected_node.node_key, "claude_vm:vm1");
    let r3b = eng
        .acquire(base_req(
            "r3b",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3b.selected_node.node_key, "claude_vm:vm2");
    assert!(r3b.stood_in);
    eng.commit(CommitRequest {
        lease_id: r3b.lease_id.clone(),
    });
    release_ok(&eng, &r3b.lease_id);
    release_ok(&eng, &holder2.lease_id);
    let r3c = eng
        .acquire(base_req(
            "r3c",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r3c.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &r3c.lease_id);

    let mut cd_req = base_req(
        "r-cd-trigger",
        "pool_1",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s-cd-trigger",
        None,
    );
    cd_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let cd_lease = eng.acquire(cd_req).await.unwrap();
    assert_eq!(cd_lease.selected_node.node_key, "claude_vm:vm1");
    eng.release(ReleaseRequest {
        lease_id: cd_lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("rate limited".to_owned()),
        retry_after_sec: Some(60),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });

    let r4 = eng
        .acquire(base_req(
            "r4",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r4.selected_node.node_key, "claude_vm:vm2");
    eng.commit(CommitRequest {
        lease_id: r4.lease_id.clone(),
    });
    release_ok(&eng, &r4.lease_id);
    eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:vm1"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });

    let r5 = eng
        .acquire(base_req(
            "r5",
            "pool_1",
            "claude-opus-4-6",
            ModelFamily::Claude,
            "s-home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(r5.selected_node.node_key, "claude_vm:vm2");
    release_ok(&eng, &r5.lease_id);
}

pub(crate) async fn runtime_max_concurrency_and_kernel_busy_telemetry_guard_preserve_session_stick()
{
    let eng = SchedulerEngine::new(EngineOptions::default());
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_rt_guard"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let seed = eng
        .acquire(base_req(
            "seed_pin",
            "pool_rt_guard",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng, &seed.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            runtime_max_concurrency: Some(Some(2)),
            ..Default::default()
        }],
    });
    let live_clamped = eng.live_snapshot();
    assert_eq!(live_clamped.nodes[0].max_concurrency, 4);
    assert_eq!(live_clamped.nodes[0].effective_max_concurrency, 2);
    assert!(!live_clamped.nodes[0].kernel_busy);

    let mut req_a = base_req(
        "rt_a",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_a",
        None,
    );
    req_a.no_queue = true;
    let mut req_b = base_req(
        "rt_b",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_b",
        None,
    );
    req_b.no_queue = true;
    let mut req_c = base_req(
        "rt_c",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_c",
        None,
    );
    req_c.no_queue = true;

    let la = eng.acquire(req_a).await.unwrap();
    let lb = eng.acquire(req_b).await.unwrap();
    let err_c = eng.acquire(req_c.clone()).await.unwrap_err();
    assert_eq!(err_c.code(), ErrorCode::PoolExhausted);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            runtime_max_concurrency: Some(None),
            ..Default::default()
        }],
    });
    assert_eq!(eng.live_snapshot().nodes[0].effective_max_concurrency, 4);
    let lc = eng.acquire(req_c).await.unwrap();
    release_ok(&eng, &la.lease_id);
    release_ok(&eng, &lb.lease_id);
    release_ok(&eng, &lc.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_busy: Some(true),
            ..Default::default()
        }],
    });
    let live_busy = eng.live_snapshot();
    assert!(live_busy.nodes[0].schedulable);
    assert!(live_busy.nodes[0].kernel_busy);

    let mut req_pin_busy = base_req(
        "pin_busy",
        "pool_rt_guard",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_pin",
        None,
    );
    req_pin_busy.no_queue = true;
    let busy_err = eng.acquire(req_pin_busy).await.unwrap_err();
    assert_eq!(busy_err.code(), ErrorCode::SessionNodeBusy);
    let ScheduleError::SessionNodeBusy { explain, .. } = busy_err else {
        panic!("expected SessionNodeBusy");
    };
    assert!(
        explain
            .affinity
            .notes
            .iter()
            .any(|n| n.why == AffinityWhy::SessionSpillBusy && n.node == "claude_vm:vm1")
    );

    let sticks = eng.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_pin")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks.bindings.len(), 1);
    assert_eq!(sticks.bindings[0].node_key, "claude_vm:vm1");

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_busy: Some(false),
            ..Default::default()
        }],
    });
    let resumed = eng
        .acquire(base_req(
            "pin_resumed",
            "pool_rt_guard",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resumed.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(resumed.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &resumed.lease_id);
}

pub(crate) async fn kernel_ready_slots_zero_blocks_new_sessions_but_keeps_own_sticky_session() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_ready_slots"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let seed = eng
        .acquire(base_req(
            "seed_pin",
            "pool_ready_slots",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    eng.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng, &seed.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(Some(0)),
            ..Default::default()
        }],
    });
    let live = eng.live_snapshot();
    let node = &live.nodes[0];
    assert!(node.schedulable, "a full kernel must not flip schedulable");
    assert_eq!(node.kernel_ready_slots, Some(0));
    let pool = &live.pools[0];
    let entry = pool
        .ranked_nodes
        .iter()
        .find(|e| e.node_key == "claude_vm:vm1")
        .expect("vm1 must stay in the ranked pool view");
    assert!(
        entry.restricted,
        "kernel-ready-slots=0 must mark the node restricted in the rank view"
    );
    assert_eq!(entry.restrict_reasons, [RestrictReason::KernelBusy]);
    assert_eq!(node.restrict_reasons, entry.restrict_reasons);
    assert!(!node.kernel_busy);

    let mut req_new = base_req(
        "new_session",
        "pool_ready_slots",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_new",
        None,
    );
    req_new.no_queue = true;
    let err_new = eng.acquire(req_new).await.unwrap_err();
    assert_eq!(err_new.code(), ErrorCode::PoolExhausted);

    let mut admin = base_req(
        "diagnostic",
        "pool_ready_slots",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_admin",
        None,
    );
    admin.is_admin_diagnostic = true;
    admin.pin_node_key = Some(CompactString::const_new("claude_vm:vm1"));
    let diagnostic = eng.acquire(admin).await.unwrap();
    release_ok(&eng, &diagnostic.lease_id);

    let resumed = eng
        .acquire(base_req(
            "pin_resumed",
            "pool_ready_slots",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_pin",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resumed.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(resumed.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&eng, &resumed.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(Some(2)),
            ..Default::default()
        }],
    });
    let mut req_new2 = base_req(
        "new_session2",
        "pool_ready_slots",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_new2",
        None,
    );
    req_new2.no_queue = true;
    let admitted = eng.acquire(req_new2).await.unwrap();
    assert_eq!(admitted.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &admitted.lease_id);
    let live2 = eng.live_snapshot();
    let entry2 = live2.pools[0]
        .ranked_nodes
        .iter()
        .find(|e| e.node_key == "claude_vm:vm1")
        .expect("vm1 must stay in the ranked pool view");
    assert!(
        !entry2.restricted,
        "a freed kernel must clear the rank-view restriction"
    );
}

pub(crate) async fn kernel_ready_slots_not_reported_leaves_admission_to_the_seat_estimate() {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_ready_none"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let mut req = base_req(
        "plain",
        "pool_ready_none",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_x",
        None,
    );
    req.no_queue = true;
    let got = eng.acquire(req).await.unwrap();
    assert_eq!(got.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &got.lease_id);
    let live = eng.live_snapshot();
    assert_eq!(live.nodes[0].kernel_ready_slots, None);
    let entry = live.pools[0]
        .ranked_nodes
        .iter()
        .find(|e| e.node_key == "claude_vm:vm1")
        .expect("vm1 must stay in the ranked pool view");
    assert!(
        !entry.restricted,
        "a node without a kernel report must not be restricted by this feature"
    );

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(Some(0)),
            ..Default::default()
        }],
    });
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm1"),
            kernel_ready_slots: Some(None),
            ..Default::default()
        }],
    });
    let live2 = eng.live_snapshot();
    assert_eq!(live2.nodes[0].kernel_ready_slots, None);
    let mut req2 = base_req(
        "after_withdrawal",
        "pool_ready_none",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_w",
        None,
    );
    req2.no_queue = true;
    let got2 = eng.acquire(req2).await.unwrap();
    assert_eq!(got2.selected_node.node_key, "claude_vm:vm1");
    release_ok(&eng, &got2.lease_id);
}

pub(crate) async fn kernel_ready_slots_expire_despite_partial_updates_and_control_plane_replays() {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    eng.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_ready_prod"),
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            queue_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0)],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "claude_vm:vm1",
            NodeType::ClaudeVm,
            "vm1",
            Provider::Anthropic,
            9,
            4,
            4,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let key = CompactString::const_new("claude_vm:vm1");
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: key.clone(),
            kernel_ready_slots: Some(Some(0)),
            kernel_ready_slots_ttl_ms: Some(42_000),
            ..Default::default()
        }],
    });
    clock.advance_ms(41_999);
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::ControlPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: key.clone(),
            kernel_ready_slots: Some(Some(2)),
            ..Default::default()
        }],
    });
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: key,
            external_in_flight: Some(0),
            ..Default::default()
        }],
    });
    assert_eq!(eng.live_snapshot().nodes[0].kernel_ready_slots, Some(0));
    clock.advance_ms(1);
    let expired = eng.live_snapshot();
    assert_eq!(expired.nodes[0].kernel_ready_slots, None);
    assert!(!expired.pools[0].ranked_nodes[0].restricted);
    let mut req = base_req(
        "expired",
        "pool_ready_prod",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_after_expiry",
        None,
    );
    req.no_queue = true;
    let lease = eng.acquire(req).await.unwrap();
    release_ok(&eng, &lease.lease_id);
}

pub(crate) async fn keep_pin_on_model_gate_stand_in_remembers_reuses_reborrows_and_clears_on_ungated_spill()
 {
    let eng = SchedulerEngine::new(EngineOptions::default());
    let mut vm1_cfg = node_cfg(
        "claude_vm:vm1",
        NodeType::ClaudeVm,
        "vm1",
        Provider::Anthropic,
        9,
        1,
        4,
    );
    vm1_cfg.supported_models = vec![CompactString::const_new("claude-sonnet-4")];
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_standin"),
            session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
            unbound_idle_first_window_seconds: 0,
            members: vec![
                member_cfg("claude_vm:vm1", NodeType::ClaudeVm, "vm1", 0),
                member_cfg("claude_vm:vm2", NodeType::ClaudeVm, "vm2", 1),
                member_cfg("claude_vm:vm3", NodeType::ClaudeVm, "vm3", 2),
            ],
            ..Default::default()
        }],
        nodes: vec![
            vm1_cfg,
            node_cfg(
                "claude_vm:vm2",
                NodeType::ClaudeVm,
                "vm2",
                Provider::Anthropic,
                7,
                2,
                4,
            ),
            node_cfg(
                "claude_vm:vm3",
                NodeType::ClaudeVm,
                "vm3",
                Provider::Anthropic,
                8,
                1,
                4,
            ),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let seed = eng
        .acquire(base_req(
            "t0",
            "pool_standin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(seed.selected_node.node_key, "claude_vm:vm1");
    eng.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng, &seed.lease_id);

    let mut hold_vm3_req = base_req(
        "hold_vm3",
        "pool_standin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_other_vm3",
        None,
    );
    hold_vm3_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let hold_vm3 = eng.acquire(hold_vm3_req).await.unwrap();
    assert_eq!(hold_vm3.selected_node.node_key, "claude_vm:vm3");

    let mut t1_req = base_req(
        "t1_gated",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t1_req.keep_pin_on_model_gate = true;
    t1_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t1 = eng.acquire(t1_req).await.unwrap();
    assert_eq!(t1.selected_node.node_key, "claude_vm:vm2");
    assert!(t1.keep_session_pin);
    assert!(t1.stood_in);
    eng.commit(CommitRequest {
        lease_id: t1.lease_id.clone(),
    });
    release_ok(&eng, &t1.lease_id);
    release_ok(&eng, &hold_vm3.lease_id);

    let sticks_after_t1 = eng.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_home")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks_after_t1.bindings[0].node_key, "claude_vm:vm1");

    let mut t2_req = base_req(
        "t2_gated",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t2_req.keep_pin_on_model_gate = true;
    t2_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t2 = eng.acquire(t2_req).await.unwrap();
    assert_eq!(t2.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t2.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    assert!(t2.keep_session_pin);
    assert!(t2.stood_in);
    eng.commit(CommitRequest {
        lease_id: t2.lease_id.clone(),
    });
    release_ok(&eng, &t2.lease_id);

    let t3 = eng
        .acquire(base_req(
            "t3_home",
            "pool_standin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t3.selected_node.node_key, "claude_vm:vm1");
    assert_eq!(t3.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert!(!t3.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: t3.lease_id.clone(),
    });
    release_ok(&eng, &t3.lease_id);

    let mut t4_req = base_req(
        "t4_gated",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t4_req.keep_pin_on_model_gate = true;
    t4_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t4 = eng.acquire(t4_req).await.unwrap();
    assert_eq!(t4.selected_node.node_key, "claude_vm:vm2");
    assert_eq!(
        t4.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    eng.commit(CommitRequest {
        lease_id: t4.lease_id.clone(),
    });
    release_ok(&eng, &t4.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(false),
            ..Default::default()
        }],
    });
    let mut t5_req = base_req(
        "t5_reborrow",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t5_req.keep_pin_on_model_gate = true;
    t5_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t5 = eng.acquire(t5_req).await.unwrap();
    assert_eq!(t5.selected_node.node_key, "claude_vm:vm3");
    assert!(t5.keep_session_pin);
    assert!(t5.stood_in);
    eng.commit(CommitRequest {
        lease_id: t5.lease_id.clone(),
    });
    release_ok(&eng, &t5.lease_id);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:vm2"),
            schedulable: Some(true),
            ..Default::default()
        }],
    });
    let mut t5_verify_req = base_req(
        "t5_verify_vm3",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t5_verify_req.keep_pin_on_model_gate = true;
    t5_verify_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let t5_verify = eng.acquire(t5_verify_req).await.unwrap();
    assert_eq!(t5_verify.selected_node.node_key, "claude_vm:vm3");
    assert_eq!(
        t5_verify.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    release_ok(&eng, &t5_verify.lease_id);

    let mut cd_vm1_req = base_req(
        "cd_vm1",
        "pool_standin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_cd_vm1",
        None,
    );
    cd_vm1_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm1")];
    let cd_vm1 = eng.acquire(cd_vm1_req).await.unwrap();
    assert_eq!(cd_vm1.selected_node.node_key, "claude_vm:vm1");
    eng.release(ReleaseRequest {
        lease_id: cd_vm1.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("rate limited".to_owned()),
        retry_after_sec: Some(60),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    let mut hold_vm3_t6_req = base_req(
        "hold_vm3_t6",
        "pool_standin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_occupy_vm3",
        None,
    );
    hold_vm3_t6_req.exclude_nodes = vec![CompactString::const_new("claude_vm:vm1")];
    let hold_vm3_t6 = eng.acquire(hold_vm3_t6_req).await.unwrap();
    assert_eq!(hold_vm3_t6.selected_node.node_key, "claude_vm:vm3");

    let t6 = eng
        .acquire(base_req(
            "t6_ungated_spill",
            "pool_standin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_home",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(t6.selected_node.node_key, "claude_vm:vm2");
    assert!(!t6.keep_session_pin);
    eng.commit(CommitRequest {
        lease_id: t6.lease_id.clone(),
    });
    release_ok(&eng, &t6.lease_id);
    eng.unrest(UnrestRequest {
        node_key: CompactString::const_new("claude_vm:vm1"),
        model_scope: None,
        permanent_only: false,
        ..Default::default()
    });
    release_ok(&eng, &hold_vm3_t6.lease_id);

    let sticks_after_t6 = eng.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_home")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks_after_t6.bindings[0].node_key, "claude_vm:vm2");

    let mut t7_req = base_req(
        "t7_prove_cleared",
        "pool_standin",
        "claude-opus-4-6",
        ModelFamily::Claude,
        "s_home",
        None,
    );
    t7_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("claude_vm:vm3")];
    t7_req.keep_pin_on_model_gate = true;
    t7_req.model_gated_node_keys = vec![CompactString::const_new("claude_vm:vm2")];
    let t7 = eng.acquire(t7_req).await.unwrap();
    assert_eq!(t7.selected_node.node_key, "claude_vm:vm3");
    assert_eq!(t7.explain.affinity.why, Some(AffinityWhy::TierRanked));
    release_ok(&eng, &t7.lease_id);
}

pub(crate) async fn openai_recovery_warmup_caps_effective_concurrency_until_expiry_or_redegrade() {
    let now_ms = 1_770_000_000_000u64;
    let clock = Arc::new(scheduler_core::ManualClock::new(now_ms));
    let eng = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut node_big = node_cfg(
        "codex_vm:vm_big",
        NodeType::CodexVm,
        "vm_big",
        Provider::Openai,
        6,
        3,
        16,
    );
    node_big.capacity.sticky_overflow = 2;
    let node_small = node_cfg(
        "codex_vm:vm_small",
        NodeType::CodexVm,
        "vm_small",
        Provider::Openai,
        6,
        1,
        16,
    );
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![
            PoolConfig {
                id: CompactString::const_new("pool_big"),
                session_overflow_policy: SessionOverflowPolicy::Strict,
                session_busy_wait_ms: 0,
                queue_wait_ms: 0,
                unbound_idle_first_window_seconds: 0,
                members: vec![member_cfg(
                    "codex_vm:vm_big",
                    NodeType::CodexVm,
                    "vm_big",
                    0,
                )],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("pool_small"),
                session_overflow_policy: SessionOverflowPolicy::Strict,
                session_busy_wait_ms: 0,
                queue_wait_ms: 0,
                unbound_idle_first_window_seconds: 0,
                members: vec![member_cfg(
                    "codex_vm:vm_small",
                    NodeType::CodexVm,
                    "vm_small",
                    0,
                )],
                ..Default::default()
            },
        ],
        nodes: vec![node_big, node_small],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_warmup"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let warmup_until = now_ms + 24 * 3_600_000;
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("codex_vm:vm_big"),
                openai_degraded: Some(false),
                openai_degraded_restricted: Some(false),
                openai_recovery_warmup: Some(Some(RecoveryWarmupTelemetry {
                    max_concurrency: 1,
                    until_ms: warmup_until,
                })),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("codex_vm:vm_small"),
                openai_degraded: Some(false),
                openai_degraded_restricted: Some(false),
                openai_recovery_warmup: Some(Some(RecoveryWarmupTelemetry {
                    max_concurrency: 2,
                    until_ms: warmup_until,
                })),
                ..Default::default()
            },
        ],
    });

    let live = eng.live_snapshot();
    let big_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "codex_vm:vm_big")
        .unwrap();
    assert_eq!(big_live.max_concurrency, 3);
    assert_eq!(big_live.effective_max_concurrency, 1);
    assert_eq!(big_live.sticky_overflow_usable, 0);

    let small_live = live
        .nodes
        .iter()
        .find(|n| n.node_key == "codex_vm:vm_small")
        .unwrap();
    assert_eq!(small_live.max_concurrency, 1);
    assert_eq!(small_live.effective_max_concurrency, 1);

    let mk_req = |rid: &str, pool: &str, sid: &str| {
        let mut r = base_req(rid, pool, "gpt-5.4", ModelFamily::Openai, sid, None);
        r.no_queue = true;
        r
    };

    let l1 = eng.acquire(mk_req("r1", "pool_big", "s1")).await.unwrap();
    let err2 = eng
        .acquire(mk_req("r2", "pool_big", "s2"))
        .await
        .unwrap_err();
    assert_eq!(err2.code(), ErrorCode::PoolExhausted);

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("codex_vm:vm_big"),
            ..Default::default()
        }],
    });
    let err2_partial = eng
        .acquire(mk_req("r2_partial", "pool_big", "s2"))
        .await
        .unwrap_err();
    assert_eq!(err2_partial.code(), ErrorCode::PoolExhausted);

    clock.set(warmup_until);
    let live_after_expiry = eng.live_snapshot();
    let big_after_expiry = live_after_expiry
        .nodes
        .iter()
        .find(|n| n.node_key == "codex_vm:vm_big")
        .unwrap();
    assert_eq!(big_after_expiry.max_concurrency, 3);
    assert_eq!(big_after_expiry.effective_max_concurrency, 3);
    assert_eq!(big_after_expiry.sticky_overflow_usable, 2);

    let l2 = eng
        .acquire(mk_req("r2_ok", "pool_big", "s2"))
        .await
        .unwrap();
    let l3 = eng
        .acquire(mk_req("r3_ok", "pool_big", "s3"))
        .await
        .unwrap();
    release_ok(&eng, &l1.lease_id);
    release_ok(&eng, &l2.lease_id);
    release_ok(&eng, &l3.lease_id);

    let warmup_until_2 = warmup_until + 3_600_000;
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("codex_vm:vm_big"),
            openai_recovery_warmup: Some(Some(RecoveryWarmupTelemetry {
                max_concurrency: 1,
                until_ms: warmup_until_2,
            })),
            ..Default::default()
        }],
    });
    assert_eq!(
        eng.live_snapshot()
            .nodes
            .iter()
            .find(|n| n.node_key == "codex_vm:vm_big")
            .unwrap()
            .effective_max_concurrency,
        1
    );

    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("codex_vm:vm_big"),
            openai_degraded: Some(true),
            openai_degraded_restricted: Some(true),
            ..Default::default()
        }],
    });
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("codex_vm:vm_big"),
            openai_degraded: Some(false),
            openai_degraded_restricted: Some(false),
            ..Default::default()
        }],
    });
    assert_eq!(
        eng.live_snapshot()
            .nodes
            .iter()
            .find(|n| n.node_key == "codex_vm:vm_big")
            .unwrap()
            .effective_max_concurrency,
        3
    );
}

pub(crate) async fn openai_recovery_warmup_expiry_wakes_queued_waiter_without_telemetry() {
    let now_ms = 1_770_000_000_000u64;
    let clock = Arc::new(scheduler_core::ManualClock::new(now_ms));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    let snap = ConfigSnapshot {
        config_version: 1,
        pools: vec![PoolConfig {
            id: CompactString::const_new("pool_warmup_wake"),
            queue_max: 8,
            queue_wait_ms: 2_500,
            recovery_wait_ms: 2_500,
            session_overflow_policy: SessionOverflowPolicy::Strict,
            session_busy_wait_ms: 0,
            unbound_idle_first_window_seconds: 0,
            members: vec![member_cfg(
                "codex_vm:vm_wake",
                NodeType::CodexVm,
                "vm_wake",
                0,
            )],
            ..Default::default()
        }],
        nodes: vec![node_cfg(
            "codex_vm:vm_wake",
            NodeType::CodexVm,
            "vm_wake",
            Provider::Openai,
            6,
            3,
            16,
        )],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_warmup_wake"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });

    let warmup_until = now_ms + 500;
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("codex_vm:vm_wake"),
            openai_recovery_warmup: Some(Some(RecoveryWarmupTelemetry {
                max_concurrency: 1,
                until_ms: warmup_until,
            })),
            ..Default::default()
        }],
    });

    let l1 = eng
        .acquire(base_req(
            "req_1",
            "pool_warmup_wake",
            "gpt-5.4",
            ModelFamily::Openai,
            "s1",
            None,
        ))
        .await
        .unwrap();

    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move {
            eng.acquire(base_req(
                "req_2",
                "pool_warmup_wake",
                "gpt-5.4",
                ModelFamily::Openai,
                "s2",
                None,
            ))
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!waiter.is_finished());
    assert_eq!(eng.live_snapshot().pools[0].queue_depth, 1);

    clock.advance_ms(600);
    let acq = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("warmup expiry must wake queued waiter via cooldown heap")
        .unwrap()
        .expect("waiter must acquire once warmup expires without telemetry");
    assert_eq!(acq.selected_node.node_key, "codex_vm:vm_wake");
    release_ok(&eng, &l1.lease_id);
    release_ok(&eng, &acq.lease_id);
}
