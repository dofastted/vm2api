//! Bounded pool queues, admission queue priority/cancellation, wake rechecks, idempotency cache, lease TTL/heartbeat/epoch, and commit/stickiness lifecycle.

use super::fixtures::{boot_pool, member, node_cfg, release_ok, req};
use compact_str::CompactString;
use scheduler_core::EngineOptions;
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn full_pool_bounded_queue_reincludes_spill_exclude_and_enforces_queue_max() {
    // Single-node pool with cap 1 and queue_max = 1:
    // Also exercises spill_exclude re-inclusion when machine home is the only node!
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 1_500,
        queue_max: 1,
        members: vec![member("claude_vm:only", "only", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:only", "only", 8, 10, 1, 1)],
        vec![],
    );

    let mut r1_req = req("r1", "p1", "m", "s1");
    r1_req.machine_id = Some(CompactString::const_new("m1"));
    let r1 = eng.acquire(r1_req).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    // S2 on same machine m1 hits MachineHomeCapacitySpill -> spill_exclude=[only] -> enters
    // full-pool queue which RE-INCLUDES `only`!
    let eng2 = Arc::clone(&eng);
    let h2 = tokio::spawn(async move {
        let mut r2_req = req("r2", "p1", "m", "s2");
        r2_req.machine_id = Some(CompactString::const_new("m1"));
        eng2.acquire(r2_req).await
    });

    tokio::time::sleep(Duration::from_millis(25)).await;

    // S3 exceeds queue_max=1 -> immediately 429 PoolQueueFull!
    let err3 = eng.acquire(req("r3", "p1", "m", "s3")).await.err().unwrap();
    assert_eq!(err3.code(), ErrorCode::PoolQueueFull);
    assert_eq!(err3.http_status_code(), 429);

    // Release S1 -> S2 steals slot immediately via Notify!
    release_ok(&eng, &r1.lease_id);
    let r2 = tokio::time::timeout(Duration::from_secs(1), h2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:only");
    assert_eq!(
        r2.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    release_ok(&eng, &r2.lease_id);
}

/// A queued request is admitted once (Stage 0) and woken later by
/// `try_reserve_node`. If the node turns continuing-only while the request
/// waits, its freed slot must not go to a brand-new conversation; sessions
/// pinned there (own/parent stick, `continuing_node_keys`) still wake onto it.
async fn queue_wake_rechecks_new_session_gate(
    flip: NodeTelemetryUpdate,
    honors_continuing_keys: bool,
) {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        queue_wait_ms: 300,
        queue_max: 4,
        members: vec![member("claude_vm:only", "only", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:only", "only", 8, 10, 1, 8)],
        vec![],
    );

    // s1 fills the only slot and pins its conversation there.
    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    // A new conversation is admitted while the node is open and queues.
    let eng2 = Arc::clone(&eng);
    let h_new = tokio::spawn(async move { eng2.acquire(req("r2", "p1", "m", "s2")).await });
    tokio::time::sleep(Duration::from_millis(25)).await;

    // The node closes to new conversations, then frees its slot.
    eng.update_telemetry(TelemetryBatchRequest {
        nodes: vec![flip],
        ..Default::default()
    });
    release_ok(&eng, &r1.lease_id);
    let err = tokio::time::timeout(Duration::from_secs(2), h_new)
        .await
        .unwrap()
        .unwrap()
        .expect_err("queued new conversation must not wake onto a continuing-only node");
    assert_eq!(err.code(), ErrorCode::PoolExhausted);

    // A sub-agent of the pinned conversation still wakes onto it.
    let r3 = eng.acquire(req("r3", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r3.selected_node.node_key, "claude_vm:only");
    let eng3 = Arc::clone(&eng);
    let h_sub = tokio::spawn(async move {
        let mut sub = req("r4", "p1", "m", "s1-sub");
        sub.parent_session_id = Some(CompactString::const_new("s1"));
        eng3.acquire(sub).await
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    release_ok(&eng, &r3.lease_id);
    let r4 = tokio::time::timeout(Duration::from_secs(2), h_sub)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(r4.selected_node.node_key, "claude_vm:only");
    assert_eq!(
        r4.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );

    // So does a verified committed session passed via `continuing_node_keys`.
    if honors_continuing_keys {
        let eng5 = Arc::clone(&eng);
        let h_old = tokio::spawn(async move {
            let mut old = req("r5", "p1", "m", "s-old");
            old.continuing_node_keys = vec![CompactString::const_new("claude_vm:only")];
            eng5.acquire(old).await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        release_ok(&eng, &r4.lease_id);
        let r5 = tokio::time::timeout(Duration::from_secs(2), h_old)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(r5.selected_node.node_key, "claude_vm:only");
        release_ok(&eng, &r5.lease_id);
    } else {
        release_ok(&eng, &r4.lease_id);
    }
}

pub(super) async fn queue_wake_rechecks_new_sessions_blocked() {
    queue_wake_rechecks_new_session_gate(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:only"),
            new_sessions_blocked: Some(true),
            ..Default::default()
        },
        true,
    )
    .await;
}

pub(super) async fn queue_wake_rechecks_host_memory_pressure() {
    queue_wake_rechecks_new_session_gate(
        NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:only"),
            host_memory_pressure: Some(true),
            ..Default::default()
        },
        false,
    )
    .await;
}

pub(super) async fn idempotency_cache_rejects_released_acquire_lease() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)],
        vec![],
    );
    let request = req("released", "p1", "m", "s1");
    let lease = eng.acquire(request.clone()).await.unwrap();
    release_ok(&eng, &lease.lease_id);
    assert_eq!(
        eng.acquire(request).await.unwrap_err().code(),
        ErrorCode::LeaseNotFound
    );
    assert_eq!(eng.node_inflight("claude_vm:n1"), 0);
    let fresh = eng.acquire(req("fresh", "p1", "m", "s1")).await.unwrap();
    assert_ne!(fresh.lease_id, lease.lease_id);
    release_ok(&eng, &fresh.lease_id);
}

pub(super) async fn idempotency_cache_rejects_released_switch_lease() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1),
            node_cfg("claude_vm:n2", "n2", 8, 10, 1, 1),
        ],
        vec![],
    );
    let first = eng.acquire(req("switch", "p1", "m", "s1")).await.unwrap();
    let mut next = req("switch", "p1", "m", "s1");
    next.attempt_no = 2;
    let request = SwitchRequest {
        release_lease_id: first.lease_id,
        failure: FailureReport {
            http_status: 400,
            error_class: ErrorClass::Client4xx,
            ..Default::default()
        },
        next_attempt: next,
    };
    let switched = eng.switch(request.clone()).await.unwrap();
    assert_eq!(
        eng.switch(request.clone()).await.unwrap().lease_id,
        switched.lease_id
    );
    release_ok(&eng, &switched.lease_id);
    assert_eq!(
        eng.switch(request).await.unwrap_err().code(),
        ErrorCode::LeaseNotFound
    );
    assert_eq!(
        eng.node_inflight("claude_vm:n1") + eng.node_inflight("claude_vm:n2"),
        0
    );
}

pub(super) async fn idempotency_cache_rejects_expired_lease_before_reaping() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions {
            lease_ttl_ms: 1,
            ..Default::default()
        },
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)],
        vec![],
    );
    let request = req("expired", "p1", "m", "s1");
    let lease = eng.acquire(request.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        eng.acquire(request).await.unwrap_err().code(),
        ErrorCode::LeaseNotFound
    );
    release_ok(&eng, &lease.lease_id);
}

pub(super) async fn idempotency_cache_returns_same_lease_for_same_request_and_attempt() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
        vec![],
    );

    let r1 = eng.acquire(req("req_dup", "p1", "m", "s1")).await.unwrap();
    let r2 = eng.acquire(req("req_dup", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r1.lease_id, r2.lease_id);
    assert_eq!(
        eng.node_inflight("claude_vm:n1"),
        1,
        "must not double-reserve slot"
    );
    release_ok(&eng, &r1.lease_id);
}

pub(super) async fn lease_ttl_expiration_releases_slot_and_session_gate_while_heartbeat_renews() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions {
            lease_ttl_ms: 80,
            ..Default::default()
        },
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s_exp")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Heartbeat extends TTL so reap does NOT kill it yet!
    let hb = eng.heartbeat(HeartbeatRequest {
        controller_epoch: CompactString::const_new("ep1"),
        lease_ids: vec![r1.lease_id.clone(), CompactString::const_new("missing_ls")],
    });
    assert_eq!(hb.renewed, 1);
    assert_eq!(hb.missing.len(), 1);
    assert_eq!(eng.reap_expired(), 0);

    // Queue R2 on same session
    let eng2 = Arc::clone(&eng);
    let h2 = tokio::spawn(async move { eng2.acquire(req("r2", "p1", "m", "s_exp")).await });
    let gk = ScopedSessionKey::for_api_key("p1", ModelFamily::Claude, "k1", "s_exp");
    while eng.session_gates.peek(&gk).1 < 1 {
        tokio::task::yield_now().await;
    }

    // Let lease expire without heartbeat -> reap releases BOTH slot & SessionGate, waking R2!
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(eng.reap_expired(), 1);

    let r2 = tokio::time::timeout(Duration::from_secs(1), h2)
        .await
        .expect("R2 must wake after lease reap")
        .unwrap()
        .unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:n1");
    release_ok(&eng, &r2.lease_id);
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);
}

pub(super) async fn controller_epoch_bootstrap_reaps_orphan_leases_and_session_gates() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let nodes = vec![node_cfg("claude_vm:n1", "n1", 8, 10, 1, 1)];
    let eng = boot_pool(
        EngineOptions::default(),
        pool.clone(),
        nodes.clone(),
        vec![],
    );

    let _orphan = eng
        .acquire(req("r_orph", "p1", "m", "s_orph"))
        .await
        .unwrap();
    assert_eq!(eng.health().active_leases, 1);
    assert_eq!(eng.health().active_session_gates, 1);
    assert_eq!(eng.node_inflight("claude_vm:n1"), 1);

    // Node restarts with new controller_epoch = "ep2"
    let boot2 = eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep2"),
        role: Role::Leader,
        config_version: Some(2),
        config_snapshot: ConfigSnapshot {
            config_version: 2,
            pools: vec![pool],
            nodes,
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    assert_eq!(boot2.orphans_reaped, 1);
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);
    assert_eq!(eng.node_inflight("claude_vm:n1"), 0);
}

pub(super) async fn commit_is_idempotent_and_handles_unknown_lease() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![member("claude_vm:n1", "n1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![node_cfg("claude_vm:n1", "n1", 8, 10, 4, 4)],
        vec![],
    );

    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    let c1 = eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    assert!(c1.committed && !c1.already_committed && c1.lease_found);
    let c2 = eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    assert!(c2.committed && c2.already_committed && c2.lease_found);

    let c3 = eng.commit(CommitRequest {
        lease_id: CompactString::const_new("no_such_lease"),
    });
    assert!(!c3.committed && !c3.lease_found);

    // Release is also idempotent
    let rel1 = eng.release(ReleaseRequest {
        lease_id: r1.lease_id.clone(),
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert!(rel1.released);
    let rel2 = eng.release(ReleaseRequest {
        lease_id: r1.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: None,
        error_class: None,
        error_signature: None,
        error_message: None,
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert!(!rel2.released);
}

pub(super) async fn hard_failure_before_commit_unbinds_stale_session_stick() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 5, 10, 4, 4),
        ],
        vec![],
    );

    // Establish session s1 on n1
    let r1 = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    eng.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    release_ok(&eng, &r1.lease_id);
    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 1);

    // Turn 2 hits n1 but fails BEFORE commit -> releases & unbinds stale session stick!
    let r2 = eng.acquire(req("r2", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r2.selected_node.node_key, "claude_vm:n1");
    eng.release(ReleaseRequest {
        lease_id: r2.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(500),
        error_class: Some(ErrorClass::Server5xx),
        error_signature: None,
        error_message: Some("boom".to_owned()),
        retry_after_sec: None,
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    assert_eq!(eng.query_sticky(&StickyQuery::default()).total, 0);
}

pub(super) async fn aborted_timeout_and_request_fault_releases_keep_session_stick() {
    let pool = PoolConfig {
        id: CompactString::const_new("p1"),
        members: vec![
            member("claude_vm:n1", "n1", MemberRole::Active, 1),
            member("claude_vm:n2", "n2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let eng = boot_pool(
        EngineOptions::default(),
        pool,
        vec![
            node_cfg("claude_vm:n1", "n1", 9, 10, 4, 4),
            node_cfg("claude_vm:n2", "n2", 5, 10, 4, 4),
        ],
        vec![],
    );

    let r0 = eng.acquire(req("r0", "p1", "m", "s1")).await.unwrap();
    assert_eq!(r0.selected_node.node_key, "claude_vm:n1");
    eng.commit(CommitRequest {
        lease_id: r0.lease_id.clone(),
    });
    release_ok(&eng, &r0.lease_id);

    let cases = [
        (ReleaseOutcome::Aborted, None, None),
        (ReleaseOutcome::Timeout, None, None),
        (ReleaseOutcome::Error, Some(400u16), None),
        (
            ReleaseOutcome::Error,
            Some(400u16),
            Some(ErrorClass::ContextTooLong),
        ),
        (
            ReleaseOutcome::Error,
            Some(503),
            Some(ErrorClass::KernelBusy),
        ),
    ];
    for (i, (outcome, status, class)) in cases.into_iter().enumerate() {
        let r = eng
            .acquire(req(&format!("t{i}"), "p1", "m", "s1"))
            .await
            .unwrap();
        assert_eq!(r.selected_node.node_key, "claude_vm:n1");
        assert_eq!(r.explain.affinity.why, Some(AffinityWhy::SessionHit));
        eng.release(ReleaseRequest {
            lease_id: r.lease_id,
            outcome,
            http_status: status,
            error_class: class,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
        let sticks = eng.query_sticky(&StickyQuery {
            scope_kind: Some(StickyScopeKind::Session),
            session_id: Some(CompactString::const_new("s1")),
            ..Default::default()
        });
        assert_eq!(
            sticks.total, 1,
            "case {i} ({outcome:?}) must keep session stick"
        );
        assert_eq!(sticks.bindings[0].node_key, "claude_vm:n1");
    }
}

pub(super) async fn pool_admission_queue_priority_queue_max_cancel_relay_and_dynamic_retry_after() {
    let eng = Arc::new(boot_pool(
        EngineOptions::default(),
        PoolConfig {
            id: CompactString::const_new("p_q"),
            queue_max: 3,
            queue_wait_ms: 5_000,
            members: vec![member("claude_vm:v1", "v1", MemberRole::Active, 1)],
            ..Default::default()
        },
        vec![node_cfg("claude_vm:v1", "v1", 9, 10, 1, 1)],
        vec![],
    ));

    // Hold the single seat
    let hold = eng
        .acquire(req("hold", "p_q", "claude-sonnet-4-6", "s_hold"))
        .await
        .unwrap();

    let order = Arc::new(parking_lot::Mutex::new(Vec::<&'static str>::new()));

    // Enqueue 3 waiters: normal_1 -> normal_2 (will abort!) -> continuing_1 (higher priority!)
    let eng1 = Arc::clone(&eng);
    let ord1 = Arc::clone(&order);
    let h_n1 = tokio::spawn(async move {
        let acq = eng1
            .acquire(req("n1", "p_q", "claude-sonnet-4-6", "s_n1"))
            .await
            .unwrap();
        ord1.lock().push("normal_1");
        acq
    });
    while eng.live_snapshot().global_queue_depth < 1 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let eng2 = Arc::clone(&eng);
    let h_n2 = tokio::spawn(async move {
        let _ = eng2
            .acquire(req("n2", "p_q", "claude-sonnet-4-6", "s_n2"))
            .await;
    });
    while eng.live_snapshot().global_queue_depth < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let eng3 = Arc::clone(&eng);
    let ord3 = Arc::clone(&order);
    let h_cont = tokio::spawn(async move {
        let mut r = req("c1", "p_q", "claude-sonnet-4-6", "s_c1");
        r.continuing_node_keys = vec![CompactString::const_new("claude_vm:v1")];
        let acq = eng3.acquire(r).await.unwrap();
        ord3.lock().push("continuing_1");
        acq
    });
    while eng.live_snapshot().global_queue_depth < 3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 4th waiter hits queue_max = 3 -> immediate PoolQueueFull!
    let overflow = eng
        .acquire(req("ovf", "p_q", "claude-sonnet-4-6", "s_ovf"))
        .await
        .unwrap_err();
    assert!(
        matches!(overflow, ScheduleError::PoolQueueFull { .. }),
        "expected PoolQueueFull at queue_max=3, got {overflow:?}"
    );

    // Abort normal_2 mid-wait -> RAII AdmissionTicketGuard decrements queue_depth to 2
    h_n2.abort();
    let _ = h_n2.await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while eng.live_snapshot().global_queue_depth != 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(eng.live_snapshot().global_queue_depth, 2);

    // Release hold -> continuing_1 MUST wake FIRST via O(1) direct handoff!
    release_ok(&eng, &hold.lease_id);
    let cont_acq = tokio::time::timeout(Duration::from_secs(2), h_cont)
        .await
        .expect("continuing_1 must wake immediately")
        .unwrap();
    release_ok(&eng, &cont_acq.lease_id);

    // Release continuing_1 -> normal_1 wakes next!
    let n1_acq = tokio::time::timeout(Duration::from_secs(2), h_n1)
        .await
        .expect("normal_1 must wake next")
        .unwrap();
    assert_eq!(*order.lock(), vec!["continuing_1", "normal_1"]);
    assert_eq!(eng.live_snapshot().global_queue_depth, 0);

    // Trigger explicit 42s 429 model cooldown -> dynamic PoolExhausted.retry_after_sec (~42s, NOT hardcoded 5s!)
    eng.release(ReleaseRequest {
        lease_id: n1_acq.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: None,
        error_message: Some("rate_limited".to_owned()),
        retry_after_sec: Some(42),
        ttft_ms: None,
        tokens_used: None,
        quota_headers: None,
        cooldown_scope: None,
        exit_id: None,
        ..Default::default()
    });
    // Drain probeOne slot first so second request hits pure PoolExhausted
    let probe = eng
        .acquire(req("prb", "p_q", "claude-sonnet-4-6", "s_prb"))
        .await
        .unwrap();
    assert_eq!(probe.explain.affinity.why, Some(AffinityWhy::ProbeOne));
    let mut r_dyn = req("dyn", "p_q", "claude-sonnet-4-6", "s_dyn");
    r_dyn.no_queue = true;
    let err = eng.acquire(r_dyn).await.unwrap_err();
    match err {
        ScheduleError::PoolExhausted {
            retry_after_sec, ..
        } => {
            let secs = retry_after_sec.expect("dynamic retry_after_sec must be set");
            assert!(
                (38..=45).contains(&secs),
                "expected dynamic retry_after_sec near 42s, got {secs}s"
            );
        }
        other => panic!("expected PoolExhausted with dynamic retry_after_sec, got {other:?}"),
    }
    release_ok(&eng, &probe.lease_id);
    assert_eq!(eng.health().active_leases, 0);
    assert_eq!(eng.health().active_session_gates, 0);
}

pub(super) async fn single_node_and_pool_queue_wake_on_own_home_preserves_stood_in() {
    // 1. WaitThenSpill & Strict single-node queue (`SessionHitAfterWait`):
    //    Waking up on the session's own pinned home must inherit `stick.stood_in` (`false`)
    //    and MUST NOT corrupt `scheduler_sticky_bindings.stood_in = true`, while still keeping
    //    `preserve_machine_home = true` so L2 `machine_sticks` is not overwritten.
    for policy in [
        SessionOverflowPolicy::WaitThenSpill,
        SessionOverflowPolicy::Strict,
    ] {
        let pool = PoolConfig {
            id: CompactString::const_new("p_single_q"),
            provider_scope: ProviderScope::Openai,
            session_overflow_policy: policy,
            session_busy_wait_ms: 2_000,
            queue_wait_ms: 2_000,
            queue_max: 8,
            machine_sticky_enabled: true,
            members: vec![
                member("codex_vm:vm1", "vm1", MemberRole::Active, 1),
                member("codex_vm:vm2", "vm2", MemberRole::Active, 2),
            ],
            ..Default::default()
        };
        let mut n1 = node_cfg("codex_vm:vm1", "vm1", 9, 10, 1, 8);
        n1.node_type = NodeType::CodexVm;
        n1.provider = Provider::Openai;
        let mut n2 = node_cfg("codex_vm:vm2", "vm2", 8, 10, 1, 8);
        n2.node_type = NodeType::CodexVm;
        n2.provider = Provider::Openai;
        let eng = boot_pool(EngineOptions::default(), pool, vec![n1, n2], vec![]);

        let make_req = |rid: &str, sid: &str, mid: Option<&str>| {
            let mut r = req(rid, "p_single_q", "gpt-5.4", sid);
            r.model_family = ModelFamily::Openai;
            r.protocol = CompactString::const_new("openai_responses");
            r.machine_id = mid.map(CompactString::from);
            r
        };

        // Pin `s_home` to vm1 (`stood_in = false`).
        let r1 = eng
            .acquire(make_req("r1", "s_home", Some("m1")))
            .await
            .unwrap();
        assert_eq!(r1.selected_node.node_key, "codex_vm:vm1");
        assert!(!r1.stood_in);
        eng.commit(CommitRequest {
            lease_id: r1.lease_id.clone(),
        });
        release_ok(&eng, &r1.lease_id);

        // Pin machine `m_other` to vm2 while vm1 is busy.
        let mut hold_req = make_req("r_hold_init", "s_blocker_0", None);
        hold_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("codex_vm:vm1")];
        let hold_vm1 = eng.acquire(hold_req).await.unwrap();
        assert_eq!(hold_vm1.selected_node.node_key, "codex_vm:vm1");
        let r_m2 = eng
            .acquire(make_req("r_m2", "s_m2", Some("m_other")))
            .await
            .unwrap();
        assert_eq!(r_m2.selected_node.node_key, "codex_vm:vm2");
        eng.commit(CommitRequest {
            lease_id: r_m2.lease_id.clone(),
        });
        release_ok(&eng, &r_m2.lease_id);

        // `s_home` arrives while vm1 is occupied by `hold_vm1` -> waits in `wait_single_node_queue`.
        let eng_w = Arc::clone(&eng);
        let h_wait = tokio::spawn(async move {
            eng_w
                .acquire(make_req("r2_wait", "s_home", Some("m_other")))
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!h_wait.is_finished(), "{policy:?} must wait on home node");

        release_ok(&eng, &hold_vm1.lease_id);
        let r2 = tokio::time::timeout(Duration::from_secs(2), h_wait)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(r2.selected_node.node_key, "codex_vm:vm1");
        assert_eq!(
            r2.explain.affinity.why,
            Some(AffinityWhy::SessionHitAfterWait),
            "{policy:?}"
        );
        assert!(
            !r2.stood_in,
            "{policy:?}: SessionHitAfterWait on own home must keep stood_in=false"
        );
        assert!(
            r2.preserve_machine_home,
            "{policy:?}: SessionHitAfterWait must preserve L2 machine home"
        );
        eng.commit(CommitRequest {
            lease_id: r2.lease_id.clone(),
        });
        release_ok(&eng, &r2.lease_id);

        // Persisted sticky binding must stay `stood_in = false`, and `m_other` must stay on vm2.
        let s_stick = eng.query_sticky(&StickyQuery {
            scope_kind: Some(StickyScopeKind::Session),
            session_id: Some(CompactString::const_new("s_home")),
            ..Default::default()
        });
        assert_eq!(s_stick.bindings.len(), 1);
        assert!(
            !s_stick.bindings[0].stood_in,
            "{policy:?}: committed sticky binding must keep stood_in=false"
        );
        let m_stick = eng.query_sticky(&StickyQuery {
            scope_kind: Some(StickyScopeKind::Machine),
            machine_id: Some(CompactString::const_new("m_other")),
            ..Default::default()
        });
        assert_eq!(m_stick.bindings[0].node_key, "codex_vm:vm2");

        // Subsequent normal `SessionHit` must also have `stood_in = false`.
        let r3 = eng
            .acquire(make_req("r3_after", "s_home", Some("m1")))
            .await
            .unwrap();
        assert_eq!(r3.selected_node.node_key, "codex_vm:vm1");
        assert!(
            !r3.stood_in,
            "{policy:?}: follow-up SessionHit must have stood_in=false"
        );
        release_ok(&eng, &r3.lease_id);
    }

    // 2. Joint pool queue (`PoolFullQueueWake`) under `SpillImmediately`:
    //    - Waking back on the session's own pinned home must keep `stood_in = false`.
    //    - Waking on a different peer node must still mark `stood_in = true` (real stand-in).
    let pool = PoolConfig {
        id: CompactString::const_new("p_joint_q"),
        provider_scope: ProviderScope::Openai,
        session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
        session_busy_wait_ms: 0,
        queue_wait_ms: 2_000,
        queue_max: 8,
        members: vec![
            member("codex_vm:vm1", "vm1", MemberRole::Active, 1),
            member("codex_vm:vm2", "vm2", MemberRole::Active, 2),
        ],
        ..Default::default()
    };
    let mut n1 = node_cfg("codex_vm:vm1", "vm1", 9, 10, 1, 8);
    n1.node_type = NodeType::CodexVm;
    n1.provider = Provider::Openai;
    let mut n2 = node_cfg("codex_vm:vm2", "vm2", 8, 10, 1, 8);
    n2.node_type = NodeType::CodexVm;
    n2.provider = Provider::Openai;
    let eng = boot_pool(EngineOptions::default(), pool, vec![n1, n2], vec![]);

    let make_req = |rid: &str, sid: &str| {
        let mut r = req(rid, "p_joint_q", "gpt-5.4", sid);
        r.model_family = ModelFamily::Openai;
        r.protocol = CompactString::const_new("openai_responses");
        r
    };

    for (sid, release_home_first, expected_node, expected_stood_in) in [
        ("s_wake_home", true, "codex_vm:vm1", false),
        ("s_wake_peer", false, "codex_vm:vm2", true),
    ] {
        // Pin session to vm1.
        let mut seed_req = make_req(&format!("seed-{sid}"), sid);
        seed_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("codex_vm:vm1")];
        let seed = eng.acquire(seed_req).await.unwrap();
        assert_eq!(seed.selected_node.node_key, "codex_vm:vm1");
        eng.commit(CommitRequest {
            lease_id: seed.lease_id.clone(),
        });
        release_ok(&eng, &seed.lease_id);

        // Saturate both vm1 and vm2 with unrelated sessions.
        let mut b1_req = make_req(&format!("b1-{sid}"), &format!("blk1-{sid}"));
        b1_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("codex_vm:vm1")];
        let b1 = eng.acquire(b1_req).await.unwrap();
        assert_eq!(b1.selected_node.node_key, "codex_vm:vm1");
        let mut b2_req = make_req(&format!("b2-{sid}"), &format!("blk2-{sid}"));
        b2_req.api_key_scope.allowed_node_keys = vec![CompactString::const_new("codex_vm:vm2")];
        let b2 = eng.acquire(b2_req).await.unwrap();
        assert_eq!(b2.selected_node.node_key, "codex_vm:vm2");

        // Enqueue `sid` into `wait_joint_pool_queues`.
        let eng_w = Arc::clone(&eng);
        let sid_owned = sid.to_owned();
        let h = tokio::spawn(async move {
            eng_w
                .acquire(make_req(&format!("w-{sid_owned}"), &sid_owned))
                .await
        });
        while eng.live_snapshot().global_queue_depth == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        if release_home_first {
            release_ok(&eng, &b1.lease_id);
        } else {
            release_ok(&eng, &b2.lease_id);
        }
        let woken = tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(woken.selected_node.node_key, expected_node, "{sid}");
        assert_eq!(
            woken.explain.affinity.why,
            Some(AffinityWhy::PoolFullQueueWake),
            "{sid}"
        );
        assert_eq!(woken.stood_in, expected_stood_in, "{sid}");
        eng.commit(CommitRequest {
            lease_id: woken.lease_id.clone(),
        });
        release_ok(&eng, &woken.lease_id);
        if release_home_first {
            release_ok(&eng, &b2.lease_id);
        } else {
            release_ok(&eng, &b1.lease_id);
        }
    }

    // 3. A session whose existing sticky binding already had `stood_in = true` keeps `stood_in = true`
    //    across `SessionHitAfterWait` (matching immediate `SessionHit`).
    let pool_s = PoolConfig {
        id: CompactString::const_new("p_already_stood_in"),
        provider_scope: ProviderScope::Openai,
        session_overflow_policy: SessionOverflowPolicy::Strict,
        session_busy_wait_ms: 2_000,
        queue_wait_ms: 2_000,
        queue_max: 8,
        members: vec![member("codex_vm:vm1", "vm1", MemberRole::Active, 1)],
        ..Default::default()
    };
    let mut n1 = node_cfg("codex_vm:vm1", "vm1", 9, 10, 1, 8);
    n1.node_type = NodeType::CodexVm;
    n1.provider = Provider::Openai;
    let now = scheduler_core::now_ms();
    let eng_s = Arc::new(scheduler_core::SchedulerEngine::new(
        EngineOptions::default(),
    ));
    eng_s.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-stood"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool_s],
            nodes: vec![n1],
            ..Default::default()
        },
        active_sticky_bindings: vec![StickyBindingDto {
            scope_kind: StickyScopeKind::Session,
            pool_id: CompactString::const_new("p_already_stood_in"),
            model_family: ModelFamily::Openai,
            identity_id: CompactString::const_new("s_stood"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("codex_vm:vm1"),
            machine_id: None,
            stood_in: true,
            bound_at_ms: now,
            last_seen_ms: now,
            expires_at_ms: now + 3_600_000,
            hits: 1,
            generation: 1,
        }],
        ..Default::default()
    });
    let make_s = |rid: &str, sid: &str| {
        let mut r = req(rid, "p_already_stood_in", "gpt-5.4", sid);
        r.model_family = ModelFamily::Openai;
        r.protocol = CompactString::const_new("openai_responses");
        r
    };
    let hold = eng_s.acquire(make_s("hold", "s_other")).await.unwrap();
    let eng_sw = Arc::clone(&eng_s);
    let h = tokio::spawn(async move { eng_sw.acquire(make_s("wait", "s_stood")).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    release_ok(&eng_s, &hold.lease_id);
    let woken = tokio::time::timeout(Duration::from_secs(2), h)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        woken.explain.affinity.why,
        Some(AffinityWhy::SessionHitAfterWait)
    );
    assert!(
        woken.stood_in,
        "pre-existing stood_in=true binding must remain stood_in=true after wait"
    );
    release_ok(&eng_s, &woken.lease_id);
}
