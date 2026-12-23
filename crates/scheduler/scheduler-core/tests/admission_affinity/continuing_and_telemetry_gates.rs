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

/// 238 keep_pin_on_model_gate: home vm1 cannot serve this model (JS gate), so
/// the turn borrows vm2 and the next turn goes home. Off: the pin follows.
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

/// 238 quotaGuardLevel `continuing` / filterByHostMemory: a node in the guard
/// band or on a memory-critical host keeps the conversations pinned to it and
/// refuses new ones.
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
    // Home dropped for a non-model reason (key scope only): pin follows, as 238
    // did for any non-model-gate exclusion.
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

/// 238: a summary fork (own session id, parent = conversation) and a seatless
/// probe (conversation's own session id) land on the conversation's pinned
/// node, and leave no stick of their own.
pub(crate) async fn ephemeral_summary_and_probe_follow_session_pin_without_sticking() {
    let eng = two_node_engine();
    // Pin s1 to vm2 by letting vm1 be unavailable for one committed turn.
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

    // The summary session left no stick: a non-ephemeral request on it ranks fresh.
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

    // Ephemeral probes without a pinned or continuing session MUST still be excluded
    // by `new_sessions_blocked` (zero behavior change when daily_session_gate is off).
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

    // Verified cross-day committed session passed via `continuing_node_keys` is admitted.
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

    // Repeated live_snapshot calls while both nodes are free must never mutate SWRR state.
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

    // Occupy vm1 with sess-1, then cool down vm2 via an error release.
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

    // Put sess-3 into the pool wait queue while vm1 is full and vm2 is cooled.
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
    // vm1 has 1 in-flight against max_concurrency=1 while its session book is 1/2:
    // the saturation split names the real cause instead of the legacy collapsed seats_full.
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

    // Release l1 so waiter wakes up and finishes cleanly.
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

    // Session "s-home" commits on vm1.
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

    // Occupy vm1 with another session so "s-home" must spill to vm2.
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

    // 1. session_affinity_first = false -> commit on spillover node vm2 keeps pin on vm1.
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

    // Next turn of "s-home" returns to vm1!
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

    // 1b. session_affinity_first = true (default): a transient busy spill is still only a stand-in,
    //     so the home pin stays on vm1 and the next turn goes back there. A fresh session is used so
    //     no stand-in node is remembered from step 1.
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

    // 2. session_affinity_first = true (default) -> commit on spillover node vm2 moves pin to vm2
    //    when home node vm1 is temporarily unavailable (e.g. rate-limit cooldown), whereas transient
    //    busy spill always preserves the home pin as a temporary stand-in.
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

    // Seed a committed session pin on vm1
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

    // 1. Dynamic runtime_max_concurrency clamps admission below static max_concurrency (4 -> 2)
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

    // Clearing runtime_max_concurrency (Some(None)) restores static ceiling 4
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

    // 2. kernel_busy blocks reservations without marking node unschedulable or evicting SessionStick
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

    // Once kernel_busy clears, s_pin resumes on vm1 with SessionHit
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

    // Seed a committed session pin on vm1 (the session whose process is resident in the kernel).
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

    // The wrap kernel reports every process slot taken (`ready_slots == 0`).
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
    // A full kernel and a full primary-session book are distinct causes (#4380).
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

    // A NEW session is refused admission for this node (nothing else in the pool).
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

    // The session already resident on the kernel keeps being served by its own process.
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

    // A freed slot re-admits new sessions again.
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

    // No kernel report at all (a native or not-yet-probed slot): admission is unchanged.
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
    // No numeric report must NOT look like a seat-saturated kernel in the rank view.
    let entry = live.pools[0]
        .ranked_nodes
        .iter()
        .find(|e| e.node_key == "claude_vm:vm1")
        .expect("vm1 must stay in the ranked pool view");
    assert!(
        !entry.restricted,
        "a node without a kernel report must not be restricted by this feature"
    );

    // An explicit withdrawal (`Some(None)`) after a numeric zero report clears the
    // capacity gate and wakes waiters (kernel switched to one that no longer reports).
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
            // Home vm1 (tier 9, cap 1, sonnet-only), stand-in vm2 (tier 7, cap 2), higher-tier vm3 (tier 8, cap 1)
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

    // Seed s_home onto claude_vm:vm1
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

    // Hold vm3 busy during Turn 1 so Turn 1 borrows tier-7 vm2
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

    // Turn 1: model-gated on vm1 -> borrows vm2 and remembers stand_in_node = vm2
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

    // Home pin stays vm1
    let sticks_after_t1 = eng.query_sticky(&StickyQuery {
        session_id: Some(CompactString::const_new("s_home")),
        record_reset: Some(false),
        ..Default::default()
    });
    assert_eq!(sticks_after_t1.bindings[0].node_key, "claude_vm:vm1");

    // Turn 2: vm3 (tier 8) is now completely free, yet gated s_home hits remembered vm2 (tier 7)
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

    // Turn 3: ungated home turn lands on vm1 and MUST preserve stand_in_node = vm2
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

    // Turn 4: gated again -> still hits remembered vm2 (SessionStandInHit) despite vm3 being tier 8!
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

    // Turn 5: stand-in vm2 becomes unschedulable -> re-borrows vm3 and updates stand_in_node to vm3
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

    // Turn 6: ungated spill due to home node cooldown migrates pinned_node to vm2 and clears stand_in_node (was vm3)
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

    // Turn 7: gating vm2 proves stand_in_node (previously vm3) was cleared -> TierRanked, NOT SessionStandInHit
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
