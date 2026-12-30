use compact_str::CompactString;
use parking_lot::Mutex;
use scheduler_core::engine::CodexTurn;
use scheduler_core::{EngineOptions, SchedulerEngine, SessionGateTable};
use scheduler_proto::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn build_two_node_engine() -> Arc<SchedulerEngine> {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let make_node = |id: &str, tier: u16| BackendNodeConfig {
        node_key: CompactString::from(format!("claude_vm:{id}")),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: Some(CompactString::const_new("max_20x")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 16,
            max_sessions: 16,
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

    let pool = PoolConfig {
        id: CompactString::const_new("pool_1"),
        slug: CompactString::const_new("pool-1"),
        name: CompactString::const_new("Pool 1"),
        provider_scope: ProviderScope::Anthropic,
        session_queue_max: 64,
        session_queue_timeout_ms: 5_000,
        members: vec![
            PoolMemberConfig {
                node_key: CompactString::const_new("claude_vm:vm1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm1"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 1,
            },
            PoolMemberConfig {
                node_key: CompactString::const_new("claude_vm:vm2"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm2"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 2,
            },
        ],
        ..Default::default()
    };

    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![make_node("vm1", 8), make_node("vm2", 8)],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });
    engine
}

fn make_req(req_id: &str, pool_id: &str, family: ModelFamily, sid: &str) -> AcquireRequest {
    AcquireRequest {
        request_id: CompactString::from(req_id),
        attempt_no: 1,
        controller_epoch: CompactString::const_new("ep1"),
        min_config_version: 1,
        origin_pool_id: CompactString::from(pool_id),
        jev_downgrade_pool_id: None,
        api_key_scope: ApiKeyScope {
            api_key_id: CompactString::const_new("key_1"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(CompactString::from(pool_id)),
            allowed_pool_ids: vec![CompactString::from(pool_id)],
            ..Default::default()
        },
        model: CompactString::const_new("claude-sonnet-4"),
        model_family: family,
        protocol: CompactString::const_new("anthropic"),
        machine_id: None,
        session_id: CompactString::from(sid),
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
    }
}

#[tokio::test]
async fn fifty_concurrent_same_session_strict_fifo_and_peak_concurrency_one() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-50-fifo");

    // Hold initial gate so all 50 followers enqueue in deterministic order!
    let initial = table.acquire(&key, false, 64, 5_000).await.unwrap();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let order = Arc::new(Mutex::new(Vec::<usize>::with_capacity(50)));

    let mut handles = Vec::with_capacity(50);
    for idx in 0..50usize {
        let t = Arc::clone(&table);
        let k = key.clone();
        let inf = Arc::clone(&in_flight);
        let pk = Arc::clone(&peak);
        let ord = Arc::clone(&order);
        let enqueued = Arc::new(tokio::sync::Notify::new());
        let enq_clone = Arc::clone(&enqueued);

        handles.push(tokio::spawn(async move {
            let fut = t.acquire(&k, false, 64, 5_000);
            tokio::pin!(fut);
            // Poll once until queued? Better: wait for peek depth in outer loop!
            enq_clone.notify_one();
            let guard = fut.await.expect("must acquire in FIFO order");
            let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
            pk.fetch_max(cur, Ordering::SeqCst);
            ord.lock().push(idx);
            tokio::task::yield_now().await;
            inf.fetch_sub(1, Ordering::SeqCst);
            drop(guard);
        }));

        // Wait until this exact waiter is queued before spawning the next so enqueue order is 0..50.
        enqueued.notified().await;
        while table.peek(&key).1 < idx + 1 {
            tokio::task::yield_now().await;
        }
    }

    assert_eq!(table.peek(&key), (true, 50));
    drop(initial);

    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(peak.load(Ordering::SeqCst), 1, "peak concurrency MUST be 1");
    assert_eq!(
        *order.lock(),
        (0..50).collect::<Vec<_>>(),
        "FIFO order MUST be strictly preserved"
    );
    assert_eq!(
        table.active_count(),
        0,
        "empty gate must be removed atomically"
    );
}

#[tokio::test]
async fn fifty_concurrent_same_session_through_full_engine_peak_concurrency_one() {
    let engine = build_two_node_engine();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(50);

    for i in 0..50usize {
        let eng = Arc::clone(&engine);
        let act = Arc::clone(&active);
        let pk = Arc::clone(&peak);
        handles.push(tokio::spawn(async move {
            let req = make_req(
                &format!("req_{i}"),
                "pool_1",
                ModelFamily::Claude,
                "550e8400-e29b-41d4-a716-446655440000",
            );
            let resp = eng.acquire(req).await.expect("acquire must succeed");
            let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
            pk.fetch_max(cur, Ordering::SeqCst);
            eng.commit(CommitRequest {
                lease_id: resp.lease_id.clone(),
            });
            tokio::task::yield_now().await;
            act.fetch_sub(1, Ordering::SeqCst);
            eng.release(ReleaseRequest {
                lease_id: resp.lease_id,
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
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(peak.load(Ordering::SeqCst), 1);
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn high_frequency_acquire_release_empty_remove_aba_regression() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-aba");
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..8 {
        let t = Arc::clone(&table);
        let k = key.clone();
        let act = Arc::clone(&active);
        let pk = Arc::clone(&peak);
        handles.push(tokio::spawn(async move {
            for _ in 0..250 {
                let g = t.acquire(&k, false, 32, 5_000).await.unwrap();
                let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                pk.fetch_max(cur, Ordering::SeqCst);
                assert_eq!(cur, 1, "ABA violation detected: concurrent gate holders!");
                act.fetch_sub(1, Ordering::SeqCst);
                drop(g);
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(peak.load(Ordering::SeqCst), 1);
    assert_eq!(table.active_count(), 0);
}

#[tokio::test]
async fn no_queue_returns_session_in_flight_immediately() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-nq");
    let _g1 = table.acquire(&key, false, 16, 5_000).await.unwrap();

    let err = table.acquire(&key, true, 16, 5_000).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::SessionInFlight);
    assert_eq!(err.http_status_code(), 429);
    assert_eq!(table.metrics.reject_in_flight.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn queue_max_returns_session_queue_full() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-qmax");
    let g1 = table.acquire(&key, false, 2, 5_000).await.unwrap();

    let t2 = Arc::clone(&table);
    let k2 = key.clone();
    let h2 = tokio::spawn(async move { t2.acquire(&k2, false, 2, 5_000).await });
    while table.peek(&key).1 < 1 {
        tokio::task::yield_now().await;
    }

    let t3 = Arc::clone(&table);
    let k3 = key.clone();
    let h3 = tokio::spawn(async move { t3.acquire(&k3, false, 2, 5_000).await });
    while table.peek(&key).1 < 2 {
        tokio::task::yield_now().await;
    }

    let err = table.acquire(&key, false, 2, 5_000).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::SessionQueueFull);
    assert_eq!(err.http_status_code(), 429);

    drop(g1);
    drop(h2.await.unwrap().unwrap());
    drop(h3.await.unwrap().unwrap());
    assert_eq!(table.active_count(), 0);
}

#[tokio::test]
async fn queue_timeout_returns_429_and_does_not_block_next_waiter() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-timeout");
    let g1 = table.acquire(&key, false, 16, 5_000).await.unwrap();

    let t2 = Arc::clone(&table);
    let k2 = key.clone();
    let h2 = tokio::spawn(async move { t2.acquire(&k2, false, 16, 40).await });
    while table.peek(&key).1 < 1 {
        tokio::task::yield_now().await;
    }

    let t3 = Arc::clone(&table);
    let k3 = key.clone();
    let h3 = tokio::spawn(async move { t3.acquire(&k3, false, 16, 2_000).await });
    while table.peek(&key).1 < 2 {
        tokio::task::yield_now().await;
    }

    let r2 = h2.await.unwrap();
    assert_eq!(r2.err().unwrap().code(), ErrorCode::SessionQueueTimeout);
    assert_eq!(table.peek(&key), (true, 1));

    drop(g1);
    let g3 = h3.await.unwrap().expect("R3 must wake after R2 timed out");
    drop(g3);
    assert_eq!(table.active_count(), 0);
}

#[tokio::test]
async fn mid_queue_abort_removes_waiters_and_never_deadlocks() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-abort");
    let g1 = table.acquire(&key, false, 16, 5_000).await.unwrap();

    let t2 = Arc::clone(&table);
    let k2 = key.clone();
    let h2 = tokio::spawn(async move { t2.acquire(&k2, false, 16, 5_000).await });
    while table.peek(&key).1 < 1 {
        tokio::task::yield_now().await;
    }

    let t3 = Arc::clone(&table);
    let k3 = key.clone();
    let h3 = tokio::spawn(async move { t3.acquire(&k3, false, 16, 5_000).await });
    while table.peek(&key).1 < 2 {
        tokio::task::yield_now().await;
    }

    let t4 = Arc::clone(&table);
    let k4 = key.clone();
    let h4 = tokio::spawn(async move { t4.acquire(&k4, false, 16, 5_000).await });
    while table.peek(&key).1 < 3 {
        tokio::task::yield_now().await;
    }

    // Abort R2 and R3 while waiting in FIFO queue!
    h2.abort();
    h3.abort();
    let _ = h2.await;
    let _ = h3.await;

    assert_eq!(table.peek(&key), (true, 1));
    drop(g1);

    let g4 = tokio::time::timeout(Duration::from_secs(2), h4)
        .await
        .expect("R4 must not deadlock")
        .unwrap()
        .unwrap();
    drop(g4);
    assert_eq!(table.active_count(), 0);
}

#[tokio::test]
async fn handoff_vs_drop_race_stress_relays_token_zero_lost_wakeups() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-race");

    for _ in 0..120 {
        let g1 = table.acquire(&key, false, 16, 2_000).await.unwrap();

        let t2 = Arc::clone(&table);
        let k2 = key.clone();
        let h2 = tokio::spawn(async move { t2.acquire(&k2, false, 16, 2_000).await });
        while table.peek(&key).1 < 1 {
            tokio::task::yield_now().await;
        }

        let t3 = Arc::clone(&table);
        let k3 = key.clone();
        let h3 = tokio::spawn(async move { t3.acquire(&k3, false, 16, 2_000).await });
        while table.peek(&key).1 < 2 {
            tokio::task::yield_now().await;
        }

        // Simultaneously drop R1 (triggering handoff to R2) AND abort R2 (triggering SessionWaitGuard::drop)!
        h2.abort();
        drop(g1);

        let _ = h2.await;
        let g3 = tokio::time::timeout(Duration::from_secs(2), h3)
            .await
            .expect("R3 MUST NEVER lose wakeup in handoff-vs-drop race")
            .unwrap()
            .unwrap();
        drop(g3);
    }

    assert_eq!(table.active_count(), 0);
}

#[tokio::test]
async fn wrong_token_cannot_release_active_holder() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-tok");
    let g1 = table.acquire(&key, false, 16, 5_000).await.unwrap();
    let bogus = scheduler_core::GateToken(g1.token().0 + 999);
    table.release(&key, bogus);
    assert_eq!(table.peek(&key), (true, 0));
    drop(g1);
    assert_eq!(table.active_count(), 0);
}

#[tokio::test]
async fn switch_keeps_session_gate_locked_until_final_release() {
    let engine = build_two_node_engine();
    let sid = "550e8400-e29b-41d4-a716-446655440011";

    // R1 acquires lease #1
    let r1 = engine
        .acquire(make_req("req_r1", "pool_1", ModelFamily::Claude, sid))
        .await
        .unwrap();

    // R2 arrives concurrently and MUST queue on SessionGate
    let eng2 = Arc::clone(&engine);
    let r2_started = Arc::new(AtomicUsize::new(0));
    let r2_started_c = Arc::clone(&r2_started);
    let h2 = tokio::spawn(async move {
        let resp = eng2
            .acquire(make_req("req_r2", "pool_1", ModelFamily::Claude, sid))
            .await
            .unwrap();
        r2_started_c.store(1, Ordering::SeqCst);
        resp
    });

    let gk = ScopedSessionKey::for_api_key("pool_1", ModelFamily::Claude, "key_1", sid);
    while engine.session_gates.peek(&gk).1 < 1 {
        tokio::task::yield_now().await;
    }

    // R1 hits 529 and executes atomic /schedule/switch -> moves to other VM!
    let mut next_req = make_req("req_r1", "pool_1", ModelFamily::Claude, sid);
    next_req.attempt_no = 2;
    let r1_switched = engine
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id.clone(),
            failure: FailureReport {
                http_status: 529,
                error_class: ErrorClass::Overloaded529,
                ..Default::default()
            },
            next_attempt: next_req,
        })
        .await
        .unwrap();

    assert_ne!(
        r1_switched.selected_node.node_key,
        r1.selected_node.node_key
    );

    // Give runtime time: R2 MUST STILL BE BLOCKED because R1 inherited immutable SessionGate!
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        r2_started.load(Ordering::SeqCst),
        0,
        "R2 MUST NOT run while R1 holds switched lease!"
    );
    assert_eq!(engine.session_gates.peek(&gk), (true, 1));

    // Release R1's switched lease -> R2 immediately unblocks!
    engine.release(ReleaseRequest {
        lease_id: r1_switched.lease_id,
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

    let r2 = tokio::time::timeout(Duration::from_secs(2), h2)
        .await
        .expect("R2 must wake after R1 final release")
        .unwrap();
    assert_eq!(r2_started.load(Ordering::SeqCst), 1);

    engine.release(ReleaseRequest {
        lease_id: r2.lease_id,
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
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn switch_failure_exhausted_releases_session_gate_and_wakes_r2() {
    let engine = build_two_node_engine();
    let sid = "550e8400-e29b-41d4-a716-446655440022";

    let r1 = engine
        .acquire(make_req("req_r1", "pool_1", ModelFamily::Claude, sid))
        .await
        .unwrap();

    let eng2 = Arc::clone(&engine);
    let h2 = tokio::spawn(async move {
        eng2.acquire(make_req("req_r2", "pool_1", ModelFamily::Claude, sid))
            .await
    });

    let gk = ScopedSessionKey::for_api_key("pool_1", ModelFamily::Claude, "key_1", sid);
    while engine.session_gates.peek(&gk).1 < 1 {
        tokio::task::yield_now().await;
    }

    // Force switch to exhaust all nodes by excluding both vm1 & vm2!
    let mut next_req = make_req("req_r1", "pool_1", ModelFamily::Claude, sid);
    next_req.attempt_no = 2;
    next_req.exclude_nodes = vec![
        CompactString::const_new("claude_vm:vm1"),
        CompactString::const_new("claude_vm:vm2"),
    ];
    let sw_err = engine
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id,
            failure: FailureReport {
                http_status: 400,
                error_class: ErrorClass::Client4xx,
                ..Default::default()
            },
            next_attempt: next_req,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(sw_err.code(), ErrorCode::PoolExhausted);

    // R2 must immediately wake up and succeed!
    let r2 = tokio::time::timeout(Duration::from_secs(2), h2)
        .await
        .expect("R2 must wake when switch fails")
        .unwrap()
        .unwrap();
    engine.release(ReleaseRequest {
        lease_id: r2.lease_id,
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
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn gate_isolates_different_pools_and_model_families() {
    let table = Arc::new(SessionGateTable::new());
    let k1 = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "same-sid");
    let k2 = ScopedSessionKey::new("pool_2", ModelFamily::Claude, "same-sid");
    let k3 = ScopedSessionKey::new("pool_1", ModelFamily::Gemini, "same-sid");

    let g1 = table.acquire(&k1, true, 16, 1_000).await.unwrap();
    let g2 = table.acquire(&k2, true, 16, 1_000).await.unwrap();
    let g3 = table.acquire(&k3, true, 16, 1_000).await.unwrap();
    assert_eq!(table.active_count(), 3);
    drop(g1);
    drop(g2);
    drop(g3);
    assert_eq!(table.active_count(), 0);
}

#[tokio::test]
async fn ephemeral_probe_bypasses_session_gate() {
    let engine = build_two_node_engine();
    let sid = "550e8400-e29b-41d4-a716-446655440033";

    // Pin only the main turn to vm2. Both nodes are eligible for the label.
    let mut main = make_req("req_r1", "pool_1", ModelFamily::Claude, sid);
    main.exclude_nodes.push("claude_vm:vm1".into());
    let r1 = engine.acquire(main).await.unwrap();
    assert_eq!(r1.selected_node.node_key, "claude_vm:vm2");
    engine.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    let mut probe_req = make_req("req_probe", "pool_1", ModelFamily::Claude, sid);
    probe_req.is_ephemeral_probe = true;
    probe_req.no_queue = true;

    // Must NOT fail with 429 session_in_flight, and must NOT increment active_sessions!
    let p_resp = engine.acquire(probe_req).await.unwrap();
    let total_active_sessions =
        engine.node_active_sessions("claude_vm:vm1") + engine.node_active_sessions("claude_vm:vm2");
    assert_eq!(
        total_active_sessions, 1,
        "only r1 should be counted in active_sessions, not ephemeral probe"
    );

    engine.release(ReleaseRequest {
        lease_id: p_resp.lease_id,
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

    let mut label = make_req("req_label", "pool_1", ModelFamily::Claude, "fork-id");
    label.session_id_source = Some("summary_fork".into());
    label.parent_session_id = Some(sid.into());
    label.is_ephemeral_probe = true;
    label.skip_session_gate = true;
    let fork = engine.acquire(label).await.unwrap();
    assert_eq!(fork.selected_node.node_key, r1.selected_node.node_key);
    assert_eq!(
        fork.explain.affinity.why,
        Some(AffinityWhy::EphemeralFollowSession)
    );
    assert_eq!(fork.session_gate_wait_ms, 0);
    assert_eq!(engine.node_active_sessions("claude_vm:vm2"), 1);
    assert_eq!(engine.node_active_sessions("claude_vm:vm1"), 0);
    release_ok_lease(&engine, fork.lease_id);

    engine.release(ReleaseRequest {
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
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn explain_peeks_session_gate_without_blocking() {
    let engine = build_two_node_engine();
    let sid = "550e8400-e29b-41d4-a716-446655440044";
    let r1 = engine
        .acquire(make_req("req_r1", "pool_1", ModelFamily::Claude, sid))
        .await
        .unwrap();

    let exp = tokio::time::timeout(
        Duration::from_millis(200),
        engine.explain(make_req("req_exp", "pool_1", ModelFamily::Claude, sid)),
    )
    .await
    .expect("explain must NEVER block on SessionGate")
    .unwrap();

    assert!(exp.ok);
    assert!(exp.explain.session_gate.busy_at_peek);
    assert_eq!(exp.explain.session_gate.queue_depth_at_peek, 0);

    engine.release(ReleaseRequest {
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
}

#[tokio::test]
async fn gate_guard_auto_releases_if_planning_fails() {
    let engine = build_two_node_engine();
    let sid = "550e8400-e29b-41d4-a716-446655440055";
    let mut bad_req = make_req("req_bad", "pool_1", ModelFamily::Claude, sid);
    bad_req.exclude_nodes = vec![
        CompactString::const_new("claude_vm:vm1"),
        CompactString::const_new("claude_vm:vm2"),
    ];
    let err = engine.acquire(bad_req).await.err().unwrap();
    assert_eq!(err.code(), ErrorCode::PoolExhausted);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn gate_rearm_preserves_original_key_and_token_across_switch() {
    let table = Arc::new(SessionGateTable::new());
    let key = ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess-rearm");
    let g1 = table.acquire(&key, false, 16, 2_000).await.unwrap();
    let (gk, tok) = g1.disarm_into_parts();
    assert_eq!(table.peek(&key), (true, 0));

    let g2 = table.rearm_guard(gk, tok);
    assert_eq!(g2.token(), tok);
    assert_eq!(table.peek(&key), (true, 0));
    drop(g2);
    assert_eq!(table.active_count(), 0);
}

/// 238 batchMember: members of a batch group are sticky to one node but two
/// requests of the same member run concurrently (no SessionGate FIFO).
#[tokio::test]
async fn batch_member_skips_session_gate_but_stays_sticky_and_counted() {
    let engine = build_two_node_engine();
    let member = "batch:key_x:group#0";
    let mk = |id: &str| {
        let mut r = make_req(id, "pool_1", ModelFamily::Claude, member);
        r.skip_session_gate = true;
        r.no_queue = true;
        r
    };
    let r1 = engine.acquire(mk("req_b1")).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });
    // Same member while r1 is in flight: no session_in_flight, same node.
    let r2 = engine.acquire(mk("req_b2")).await.unwrap();
    assert_eq!(r2.selected_node.node_key, r1.selected_node.node_key);
    assert_eq!(r2.explain.affinity.why, Some(AffinityWhy::SessionHit));
    assert_eq!(
        engine.node_active_sessions(&r1.selected_node.node_key),
        1,
        "the member is one session on its node"
    );
    for lid in [r1.lease_id, r2.lease_id] {
        engine.release(ReleaseRequest {
            lease_id: lid,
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
    }
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn engine_no_queue_serializes_same_session_and_skips_capacity_waits() {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let node = BackendNodeConfig {
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: Some(CompactString::const_new("max_20x")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 8,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 1,
            max_sessions: 1,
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
    let pool = PoolConfig {
        id: CompactString::const_new("pool_1"),
        slug: CompactString::const_new("pool-1"),
        name: CompactString::const_new("Pool 1"),
        provider_scope: ProviderScope::Anthropic,
        session_queue_max: 16,
        session_queue_timeout_ms: 5_000,
        queue_wait_ms: 5_000,
        session_busy_wait_ms: 5_000,
        session_overflow_policy: SessionOverflowPolicy::Strict,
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
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![node],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: vec![],
        ..Default::default()
    });

    let sid_a = "550e8400-e29b-41d4-a716-4466554400aa";
    let sid_b = "550e8400-e29b-41d4-a716-4466554400bb";
    let release_ok = |eng: &SchedulerEngine, lease_id: CompactString| {
        eng.release(ReleaseRequest {
            lease_id,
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
    };

    // 1. Hold vm1 with sid_a and commit sticky binding.
    let r1 = engine
        .acquire(make_req("req_nq_1", "pool_1", ModelFamily::Claude, sid_a))
        .await
        .unwrap();
    engine.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    // 2. A different session with no_queue=true skips pool queue_wait_ms (5s) and fails immediately.
    let mut other = make_req("req_nq_other", "pool_1", ModelFamily::Claude, sid_b);
    other.no_queue = true;
    let t0 = std::time::Instant::now();
    let other_err = engine.acquire(other).await.unwrap_err();
    assert_eq!(other_err.code(), ErrorCode::PoolExhausted);
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "no_queue must still skip pool capacity wait, took {:?}",
        t0.elapsed()
    );

    // A progress label skips the caller's FIFO, never the node's concurrency cap.
    let mut fork = make_req("req_summary", "pool_1", ModelFamily::Claude, sid_b);
    fork.session_id_source = Some("summary_fork".into());
    fork.is_ephemeral_probe = true;
    fork.skip_session_gate = true;
    fork.no_queue = true;
    assert_eq!(
        engine.acquire(fork).await.unwrap_err().code(),
        ErrorCode::PoolExhausted
    );

    // 3. Same-session turn 2 with no_queue=true MUST serialize via SessionGate FIFO (not 429 session_in_flight).
    let mut r2_req = make_req("req_nq_2", "pool_1", ModelFamily::Claude, sid_a);
    r2_req.no_queue = true;
    let eng_c = Arc::clone(&engine);
    let r2_handle = tokio::spawn(async move { eng_c.acquire(r2_req).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !r2_handle.is_finished(),
        "turn 2 must wait in SessionGate FIFO"
    );

    release_ok(&engine, r1.lease_id);
    let r2 = r2_handle
        .await
        .unwrap()
        .expect("no_queue same-session turn 2 must succeed after turn 1 releases");
    assert_eq!(r2.selected_node.node_key, "claude_vm:vm1");
    assert!(r2.session_gate_wait_ms >= 20);
    release_ok(&engine, r2.lease_id);

    // 4. When another session occupies sid_a's pinned node, no_queue=true still skips session_busy_wait_ms (5s).
    let rb = engine
        .acquire(make_req("req_nq_b", "pool_1", ModelFamily::Claude, sid_b))
        .await
        .unwrap();
    let mut ra_busy = make_req("req_nq_a_busy", "pool_1", ModelFamily::Claude, sid_a);
    ra_busy.no_queue = true;
    let t1 = std::time::Instant::now();
    let busy_err = engine.acquire(ra_busy).await.unwrap_err();
    assert_eq!(busy_err.code(), ErrorCode::SessionNodeBusy);
    assert!(
        t1.elapsed() < Duration::from_millis(500),
        "no_queue must still skip session_busy_wait_ms, took {:?}",
        t1.elapsed()
    );
    release_ok(&engine, rb.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn busy_continuation_does_not_inherit_another_accounts_daily_reset() {
    let now = 1_765_065_600_000; // UTC midnight
    let eng = SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::new(scheduler_core::ManualClock::new(now)),
    );
    let mut snapshot = build_two_node_engine().config_snapshot().raw.clone();
    let mut policy = AnthropicQuotaPolicy::default();
    policy.quota.daily_session_gate.enabled = true;
    policy.quota.daily_session_gate.reset_timezone = "UTC".into();
    snapshot.anthropic_quota = Some(policy);
    for node in &mut snapshot.nodes {
        node.capacity.max_concurrency = 1;
        node.quota_override = Some(NodeQuotaOverride {
            daily_session_limit: Some(1),
            ..Default::default()
        });
    }
    eng.bootstrap(BootstrapRequest {
        controller_epoch: "ep1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snapshot,
        daily_session_creations: ["vm1", "vm2"]
            .into_iter()
            .map(|id| DailySessionCreationDto {
                platform: "anthropic".into(),
                account_key: format!("claude_vm:{id}").into(),
                day_key: "2025-12-07".into(),
                session_id: format!("session-{id}").into(),
                vm_id: id.into(),
                created_at_ms: now,
            })
            .collect(),
        ..Default::default()
    });
    let request = |id: &str, session: &str| {
        let mut req = make_req(id, "pool_1", ModelFamily::Claude, session);
        req.continuing_node_keys = eng.continuing_node_keys_for_session(session, Some("anthropic"));
        req.no_queue = true;
        req
    };
    let new = eng.acquire(request("new", "new")).await.unwrap_err();
    assert_eq!(new.retry_after_sec(), Some(86_400));

    let held = eng.acquire(request("held", "session-vm1")).await.unwrap();
    assert_eq!(held.selected_node.node_key, "claude_vm:vm1");
    // A side call bypasses serialization, but not the account's concurrency limit.
    let mut side = request("side", "session-vm1");
    side.skip_session_gate = true;
    let busy = eng.acquire(side).await.unwrap_err();
    assert!(matches!(busy, ScheduleError::PoolExhausted { .. }));
    assert_eq!(busy.retry_after_sec(), Some(1));
    release_ok_lease(&eng, held.lease_id);

    let resumed = eng.acquire(request("retry", "session-vm1")).await.unwrap();
    assert_eq!(resumed.selected_node.node_key, "claude_vm:vm1");
    release_ok_lease(&eng, resumed.lease_id);
}

#[tokio::test]
async fn daily_session_gate_survives_cross_day_restart_hydration_and_drains_deltas() {
    let day1_ms: u64 = 1_765_065_600_000; // 2025-12-07T00:00:00Z
    let day2_ms: u64 = day1_ms + 86_400_000; // 2025-12-08T00:00:00Z

    let mut quota = scheduler_proto::AnthropicQuotaPolicy::default();
    quota.quota.daily_session_gate.enabled = true;
    quota.quota.daily_session_gate.reset_timezone = CompactString::const_new("UTC");
    quota
        .quota
        .daily_session_gate
        .tier_limits
        .insert(CompactString::const_new("max_5x"), 1);

    let node = BackendNodeConfig {
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: Some(CompactString::const_new("max")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 4,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 16,
            max_sessions: 16,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: Some(CompactString::const_new("acc-vm1")),
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };

    let pool = PoolConfig {
        id: CompactString::const_new("pool_daily"),
        members: vec![PoolMemberConfig {
            node_key: node.node_key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: node.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 0,
        }],
        ..Default::default()
    };

    let build_boot = |creations: Vec<scheduler_proto::DailySessionCreationDto>| BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool.clone()],
            nodes: vec![node.clone()],
            anthropic_quota: Some(quota.clone()),
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        daily_session_creations: creations,
        ..Default::default()
    };

    let eng1 = SchedulerEngine::with_clock(
        scheduler_core::EngineOptions::default(),
        Arc::new(scheduler_core::ManualClock::new(day1_ms)),
    );
    eng1.bootstrap(build_boot(vec![]));

    // Day 1: commit "sess-day1" and verify DirtyDeltaRing drains DailySessionCreationDto.
    let a1 = eng1
        .acquire(make_req(
            "r_d1",
            "pool_daily",
            ModelFamily::Claude,
            "sess-day1",
        ))
        .await
        .expect("day 1 acquire");
    eng1.commit(CommitRequest {
        lease_id: a1.lease_id.clone(),
    });
    eng1.release(ReleaseRequest {
        lease_id: a1.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: Some(200),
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

    let drained = eng1
        .drain_persistence(scheduler_proto::DrainRequest {
            max_items: 100,
            ack_batch_id: None,
            ack_only: false,
        })
        .unwrap();
    assert_eq!(drained.daily_session_creations.len(), 1);
    let dto = drained.daily_session_creations[0].clone();
    assert_eq!(dto.platform.as_str(), "anthropic");
    assert_eq!(dto.account_key.as_str(), "acc-vm1");
    assert_eq!(dto.day_key.as_str(), "2025-12-07");
    assert_eq!(dto.session_id.as_str(), "sess-day1");
    assert_eq!(dto.vm_id.as_str(), "vm1");

    // ACK clears daily_session_creations delta cleanly.
    let acked = eng1
        .drain_persistence(scheduler_proto::DrainRequest {
            max_items: 100,
            ack_batch_id: drained.batch_id,
            ack_only: true,
        })
        .unwrap();
    assert_eq!(acked.remaining, 0);

    // Day 2 after restart: boot fresh engine with hydrated DB creation from Day 1.
    let eng2 = SchedulerEngine::with_clock(
        scheduler_core::EngineOptions::default(),
        Arc::new(scheduler_core::ManualClock::new(day2_ms)),
    );
    eng2.bootstrap(build_boot(vec![dto]));

    assert_eq!(
        eng2.continuing_node_keys_for_session("sess-day1", Some("anthropic")),
        vec![CompactString::const_new("claude_vm:vm1")]
    );

    // Consume Day 2's daily new-session budget (1/1) with "sess-day2".
    let a2 = eng2
        .acquire(make_req(
            "r_d2",
            "pool_daily",
            ModelFamily::Claude,
            "sess-day2",
        ))
        .await
        .expect("day 2 first new session succeeds");
    eng2.commit(CommitRequest {
        lease_id: a2.lease_id.clone(),
    });
    eng2.release(ReleaseRequest {
        lease_id: a2.lease_id,
        outcome: ReleaseOutcome::Ok,
        http_status: Some(200),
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

    // Brand-new "sess-new" is blocked by daily_session_limit (1/1).
    let err_new = eng2
        .acquire(make_req(
            "r_new",
            "pool_daily",
            ModelFamily::Claude,
            "sess-new",
        ))
        .await
        .expect_err("brand-new session on day 2 must be blocked at limit=1");
    assert_eq!(err_new.code(), ErrorCode::PoolExhausted);

    // Cross-day continuation "sess-day1" MUST be admitted even when daily_session_limit is full!
    let a_cont = eng2
        .acquire(make_req(
            "r_cont",
            "pool_daily",
            ModelFamily::Claude,
            "sess-day1",
        ))
        .await
        .expect("cross-day hydrated continuation must bypass daily_session_limit");
    assert_eq!(a_cont.selected_node.node_key.as_str(), "claude_vm:vm1");

    // With the main turn still running and the daily budget full, the label
    // consumes a lease but does not create another active conversation.
    let mut label = make_req("r_label", "pool_daily", ModelFamily::Claude, "fork-id");
    label.session_id_source = Some("summary_fork".into());
    label.is_ephemeral_probe = true;
    label.skip_session_gate = true;
    label.no_queue = true;
    let fork = eng2.acquire(label).await.unwrap();
    assert_eq!(fork.selected_node.node_key, a_cont.selected_node.node_key);
    assert_ne!(fork.lease_id, a_cont.lease_id);
    assert_eq!(eng2.node_inflight("claude_vm:vm1"), 2);
    assert_eq!(eng2.node_active_sessions("claude_vm:vm1"), 1);
    eng2.release(ReleaseRequest {
        lease_id: fork.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert_eq!(eng2.node_inflight("claude_vm:vm1"), 1);
    assert_eq!(eng2.node_active_sessions("claude_vm:vm1"), 1);
}

#[tokio::test]
async fn empty_or_whitespace_session_id_bypasses_session_gate_and_runs_concurrently() {
    let engine = build_two_node_engine();

    let r1 = engine
        .acquire(make_req("req_empty_1", "pool_1", ModelFamily::Claude, ""))
        .await
        .expect("first empty session_id acquire must succeed");
    let r2 = tokio::time::timeout(
        Duration::from_millis(200),
        engine.acquire(make_req("req_empty_2", "pool_1", ModelFamily::Claude, "")),
    )
    .await
    .expect("empty session_id must NOT serialize in SessionGate")
    .expect("second empty session_id acquire must succeed concurrently");

    let r3 = engine
        .acquire(make_req("req_ws_1", "pool_1", ModelFamily::Claude, "   "))
        .await
        .expect("first whitespace session_id acquire must succeed");
    let r4 = tokio::time::timeout(
        Duration::from_millis(200),
        engine.acquire(make_req("req_ws_2", "pool_1", ModelFamily::Claude, "   ")),
    )
    .await
    .expect("whitespace session_id must NOT serialize in SessionGate")
    .expect("second whitespace session_id acquire must succeed concurrently");

    assert_eq!(
        engine.health().active_session_gates,
        0,
        "empty/whitespace session_id must never create SessionGate entries"
    );

    let exp = engine
        .explain(make_req("req_exp_empty", "pool_1", ModelFamily::Claude, ""))
        .await
        .unwrap();
    assert!(!exp.explain.session_gate.busy_at_peek);

    for lid in [r1.lease_id, r2.lease_id, r3.lease_id, r4.lease_id] {
        engine.release(ReleaseRequest {
            lease_id: lid,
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
    }
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn zero_session_queue_timeout_falls_back_to_default_and_waits_cleanly() {
    let engine = build_two_node_engine();
    let mut snap = engine.config_snapshot().raw.clone();
    snap.config_version = 2;
    snap.pools[0].session_queue_timeout_ms = 0;
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: 2,
                config_snapshot: snap,
            })
            .applied
    );

    let sid = "550e8400-e29b-41d4-a716-446655440099";
    let mut req1 = make_req("req_z1", "pool_1", ModelFamily::Claude, sid);
    req1.min_config_version = 2;
    let r1 = engine.acquire(req1).await.unwrap();

    let eng2 = Arc::clone(&engine);
    let mut req2 = make_req("req_z2", "pool_1", ModelFamily::Claude, sid);
    req2.min_config_version = 2;
    let h2 = tokio::spawn(async move { eng2.acquire(req2).await });

    let gk = ScopedSessionKey::for_api_key("pool_1", ModelFamily::Claude, "key_1", sid);
    while engine.session_gates.peek(&gk).1 < 1 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !h2.is_finished(),
        "session_queue_timeout_ms=0 must fall back to default 60s instead of instant 0ms timeout"
    );

    engine.release(ReleaseRequest {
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

    let r2 = tokio::time::timeout(Duration::from_secs(2), h2)
        .await
        .expect("R2 must wake after R1 releases")
        .unwrap()
        .expect("R2 must succeed with default fallback timeout");
    assert!(r2.session_gate_wait_ms >= 20);
    engine.release(ReleaseRequest {
        lease_id: r2.lease_id,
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
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn ineligible_standby_must_not_shorten_fifo_wait() {
    assert_ineligible_standby_keeps_fifo_wait(false).await;
}

#[tokio::test]
async fn live_model_ineligible_standby_returns_to_fifo_after_divert() {
    assert_ineligible_standby_keeps_fifo_wait(true).await;
}

async fn assert_ineligible_standby_keeps_fifo_wait(live_allowlist: bool) {
    let engine = build_two_node_engine();
    let mut snap = engine.config_snapshot().raw.clone();
    snap.config_version = 2;
    snap.pools[0].session_queue_timeout_ms = 60_000;
    snap.pools[0].session_overflow_policy = SessionOverflowPolicy::SpillImmediately;
    let standby = snap.nodes[1].node_key.clone();
    if !live_allowlist {
        snap.nodes[1].supported_models = vec!["other-model".into()];
        // The caller deadline has time for FIFO, but no room for this unnecessary switch buffer.
        snap.pools[0].slot_switch_enqueue_buffer_ms = 10_000;
    }
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: 2,
                config_snapshot: snap,
            })
            .applied
    );
    if live_allowlist {
        engine.update_telemetry(TelemetryBatchRequest {
            source: TelemetrySource::Full,
            nodes: vec![NodeTelemetryUpdate {
                node_key: standby.clone(),
                model_allowlist: Some(Some(vec!["other-model".into()])),
                ..Default::default()
            }],
        });
    }
    let request = |id: &str| {
        let mut req = make_req(id, "pool_1", ModelFamily::Claude, "test-session");
        req.min_config_version = 2;
        req
    };
    let mut holder = request("first");
    holder.exclude_nodes.push(standby);
    let first = engine.acquire(holder).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: first.lease_id.clone(),
    });
    let mut waiter = request("second");
    if !live_allowlist {
        waiter.max_wait_ms = Some(20_000);
    }
    let release = async {
        tokio::time::sleep(Duration::from_secs(17)).await;
        engine.release(ReleaseRequest {
            lease_id: first.lease_id.clone(),
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    };
    let (next, _) = tokio::join!(engine.acquire(waiter), release);
    let next = next.expect("an ineligible standby must leave time for the original node");
    assert_eq!(next.selected_node.node_key, first.selected_node.node_key);
    assert!(!next.stood_in);
    assert!(next.explain.slot_switch.is_none());
    assert!(next.session_gate_wait_ms >= 15_000);
    engine.release(ReleaseRequest {
        lease_id: next.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert_eq!(engine.health().active_session_gates, 0);
}

fn codex_gate_fixture(policy: SessionOverflowPolicy) -> (Arc<SchedulerEngine>, AcquireRequest) {
    let mut snap = build_two_node_engine().config_snapshot().raw.clone();
    snap.config_version = 2;
    let pool = &mut snap.pools[0];
    pool.provider_scope = ProviderScope::Openai;
    pool.session_overflow_policy = policy;
    pool.session_busy_wait_ms = 30_000;
    pool.session_queue_timeout_ms = 60_000;
    for (node, member) in snap.nodes.iter_mut().zip(&mut pool.members) {
        node.node_type = NodeType::CodexVm;
        node.node_key = format!("codex_vm:{}", node.node_id).into();
        node.provider = Provider::Openai;
        node.plan_tier = Some("plus".into());
        member.node_type = node.node_type;
        member.node_key = node.node_key.clone();
    }
    // Boot with the Codex slots: hot-added ones serve one request at a time while warming up.
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(2),
        config_snapshot: snap,
        ..Default::default()
    });
    let mut req = make_req("foreground", "pool_1", ModelFamily::Openai, "shared");
    req.model = "gpt-5.4".into();
    req.protocol = "openai_responses".into();
    req.self_contained_responses = true;
    req.min_config_version = 2;
    (engine, req)
}

#[tokio::test]
async fn codex_cancelled_turn_resumes_while_another_turn_holds_the_gate() {
    async fn check(committed: bool, self_contained: bool) {
        let (engine, mut req) = codex_gate_fixture(SessionOverflowPolicy::WaitThenSpill);
        req.self_contained_responses = self_contained;
        let first = engine.acquire(req.clone()).await.unwrap();
        if committed {
            engine.commit(CommitRequest {
                lease_id: first.lease_id.clone(),
            });
        }
        assert!(engine.cancel_codex_turn(&first.lease_id, [1; 32]));
        assert!(!engine.cancel_codex_turn(&first.lease_id, [2; 32]));
        assert_eq!(engine.health().active_session_gates, 0);
        let mut other = req.clone();
        other.request_id = "other".into();
        let holder = engine.acquire(other).await.unwrap();
        engine.commit(CommitRequest {
            lease_id: holder.lease_id.clone(),
        });
        req.request_id = "resume".into();
        let turn = CodexTurn::Text {
            current: if committed { [3; 32] } else { [1; 32] },
            previous: committed.then_some([1; 32]),
        };
        let resumed = engine
            .acquire_with_codex_turn(
                req.clone(),
                tokio::time::Instant::now() + Duration::from_secs(20),
                Some(turn),
            )
            .await
            .unwrap();
        eprintln!(
            "committed={committed}, self_contained={self_contained}, gate={}ms",
            resumed.session_gate_wait_ms
        );
        assert!(resumed.stood_in && resumed.preserve_machine_home);
        assert_ne!(
            resumed.selected_node.node_key,
            holder.selected_node.node_key
        );
        assert_eq!(
            engine.acquire(req.clone()).await.unwrap().lease_id,
            resumed.lease_id
        );
        assert_eq!(engine.health().active_leases, 2);
        engine.commit(CommitRequest {
            lease_id: resumed.lease_id.clone(),
        });
        release_ok_lease(&engine, resumed.lease_id);
        assert_eq!(engine.health().active_session_gates, 1);
        req.request_id = "replay".into();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(60),
                engine.acquire_with_codex_turn(req.clone(), deadline, Some(turn))
            )
            .await
            .is_err()
        );
        release_ok_lease(&engine, holder.lease_id);
        let next = engine.acquire(req).await.unwrap();
        assert_eq!(next.selected_node.node_key, holder.selected_node.node_key);
        release_ok_lease(&engine, next.lease_id);
        assert_eq!(engine.health().active_session_gates, 0);
        assert_eq!(engine.health().active_leases, 0);
        assert!(resumed.session_gate_wait_ms < 500);
    }
    tokio::join!(check(false, false), check(true, false), check(true, true));
}

#[tokio::test]
async fn cli_resume_needs_a_live_cancellation_same_grant_and_free_capacity() {
    for case in [
        "resume",
        "normal",
        "forged",
        "wrong-key",
        "other-slot",
        "rebound",
        "denied",
        "strict",
        "full",
        "account-cap",
        "older",
        "tool",
        "owner",
        "uncommitted",
    ] {
        let (engine, mut req) = codex_gate_fixture(if case == "strict" {
            SessionOverflowPolicy::Strict
        } else {
            SessionOverflowPolicy::WaitThenSpill
        });
        let mut snap = engine.config_snapshot().raw.clone();
        snap.config_version = 3;
        for node in &mut snap.nodes {
            node.account_session_key = Some(format!("openai:{}", node.node_id).into());
            if case == "full" {
                node.capacity.max_concurrency = 1;
                node.capacity.sticky_overflow = 3;
            }
        }
        if case == "account-cap" {
            snap.codex_quota.account_max_concurrency = 1;
        }
        assert!(
            engine
                .sync_config(ConfigSyncRequest {
                    config_version: 3,
                    config_snapshot: snap.clone()
                })
                .applied
        );
        req.self_contained_responses = false;
        let first = engine.acquire(req.clone()).await.unwrap();
        let home = first.selected_node.node_key;
        engine.commit(CommitRequest {
            lease_id: first.lease_id.clone(),
        });
        if case == "normal" {
            release_ok_lease(&engine, first.lease_id);
        } else {
            assert!(engine.cancel_codex_turn(&first.lease_id, [1; 32]));
        }
        if case == "rebound" {
            snap.config_version = 4;
            snap.codex_grant_versions.insert(home.clone(), 7);
            assert!(
                engine
                    .sync_config(ConfigSyncRequest {
                        config_version: 4,
                        config_snapshot: snap
                    })
                    .applied
            );
        }
        if case == "wrong-key" {
            req.api_key_scope.api_key_id = "other-key".into();
            req.api_key_scope.allowed_node_keys = vec![home.clone()];
        }
        if case == "other-slot" {
            req.exclude_nodes.push(home.clone());
        }
        req.request_id = "long-turn".into();
        let holder = engine.acquire(req.clone()).await.unwrap();
        if case != "uncommitted" {
            engine.commit(CommitRequest {
                lease_id: holder.lease_id.clone(),
            });
        }
        assert_eq!(
            holder.selected_node.node_key == home,
            case != "other-slot",
            "{case}"
        );
        req.request_id = "earlier".into();
        let mut older = Box::pin(engine.acquire(req.clone()));
        if case == "older" {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut older)
                    .await
                    .is_err()
            );
        }
        req.request_id = "resume".into();
        if case == "denied" {
            req.exclude_nodes.push(home.clone());
        }
        if case == "tool" {
            req.has_trailing_tool_results = true;
        }
        if case == "owner" {
            req.codex_response_node = Some(home.clone());
        }
        let turn = CodexTurn::Cli {
            current: [2; 32],
            prefix: Some(if case == "forged" { [9; 32] } else { [1; 32] }),
            interrupted: true,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let acquire = |req| engine.acquire_with_codex_turn(req, deadline, Some(turn));
        let wait = Duration::from_millis(70);
        if case == "resume" {
            let branch = tokio::time::timeout(wait, acquire(req.clone()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(branch.selected_node.node_key, home);
            assert!(branch.keep_session_pin && branch.preserve_machine_home && !branch.stood_in);
            assert_eq!(
                acquire(req.clone()).await.unwrap().lease_id,
                branch.lease_id
            );
            let mut foreign = req.clone();
            foreign.api_key_scope.api_key_id = "different".into();
            assert!(matches!(
                acquire(foreign).await,
                Err(ScheduleError::Forbidden(_))
            ));
            assert_eq!(engine.health().active_leases, 2);
            engine.commit(CommitRequest {
                lease_id: branch.lease_id.clone(),
            });
            release_ok_lease(&engine, branch.lease_id);
            req.request_id = "duplicate".into();
        }
        assert!(
            tokio::time::timeout(wait, acquire(req)).await.is_err(),
            "{case}"
        );
        assert_eq!(engine.health().active_leases, 1, "{case}");
        assert_eq!(engine.health().active_session_gates, 1);
        release_ok_lease(&engine, holder.lease_id);
        if case == "older" {
            release_ok_lease(&engine, older.await.unwrap().lease_id);
        }
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(engine.health().active_session_gates, 0);
    }
}

#[tokio::test]
async fn codex_resume_respects_ownership_capacity_and_fifo() {
    for case in [
        "ok",
        "rejected",
        "other-history",
        "strict",
        "pinned",
        "stateful",
        "tool",
        "shared-cap",
        "uncommitted",
        "fifo",
        "uncontended",
        "owner",
        "slow-finish",
    ] {
        let (engine, mut req) = codex_gate_fixture(SessionOverflowPolicy::WaitThenSpill);
        req.self_contained_responses = false;
        if case == "shared-cap" {
            let mut snap = engine.config_snapshot().raw.clone();
            snap.config_version = 3;
            snap.codex_quota.account_max_concurrency = 1;
            for node in &mut snap.nodes {
                node.account_session_key = Some("openai:shared".into());
            }
            assert!(
                engine
                    .sync_config(ConfigSyncRequest {
                        config_version: 3,
                        config_snapshot: snap
                    })
                    .applied
            );
        }
        let first = engine.acquire(req.clone()).await.unwrap();
        match case {
            "ok" => {
                engine.commit(CommitRequest {
                    lease_id: first.lease_id.clone(),
                });
                release_ok_lease(&engine, first.lease_id);
            }
            "rejected" => {
                engine.release(ReleaseRequest {
                    lease_id: first.lease_id,
                    outcome: ReleaseOutcome::Aborted,
                    ..Default::default()
                });
            }
            _ => assert!(engine.cancel_codex_turn(&first.lease_id, [1; 32])),
        }
        if case == "strict" {
            resync_pool(&engine, 3, |p| {
                p.session_overflow_policy = SessionOverflowPolicy::Strict
            });
        }
        if case == "slow-finish" {
            resync_pool(&engine, 3, |p| p.slot_switch_enqueue_buffer_ms = 150);
        }
        if case == "uncontended" {
            req.request_id = "immediate".into();
            let turn = CodexTurn::Text {
                current: [1; 32],
                previous: None,
            };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let next = engine
                .acquire_with_codex_turn(req.clone(), deadline, Some(turn))
                .await
                .unwrap();
            assert!(!next.stood_in && next.session_gate_wait_ms < 50);
            release_ok_lease(&engine, next.lease_id);
        }
        req.request_id = "holder".into();
        let holder = engine.acquire(req.clone()).await.unwrap();
        if case != "uncommitted" {
            engine.commit(CommitRequest {
                lease_id: holder.lease_id.clone(),
            });
        }
        let key = holder.selected_node.node_key.clone();
        let mut older = None;
        if case == "fifo" {
            req.request_id = "older".into();
            let mut pending = Box::pin(engine.acquire(req.clone()));
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut pending)
                    .await
                    .is_err()
            );
            older = Some(pending);
        }
        match case {
            "pinned" => req.api_key_scope.allowed_node_keys = vec![key.clone()],
            "tool" => req.is_tool_continuation = true,
            "owner" => req.codex_response_node = Some(key.clone()),
            _ => (),
        }
        let turn = if case == "stateful" {
            CodexTurn::Serial
        } else {
            CodexTurn::Text {
                current: if case == "other-history" {
                    [2; 32]
                } else {
                    [1; 32]
                },
                previous: None,
            }
        };
        req.request_id = "resume".into();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut pending = Box::pin(engine.acquire_with_codex_turn(req, deadline, Some(turn)));
        assert!(
            tokio::time::timeout(Duration::from_millis(75), &mut pending)
                .await
                .is_err(),
            "{case}"
        );
        assert_eq!(engine.health().active_leases, 1, "{case}");
        release_ok_lease(&engine, holder.lease_id);
        if let Some(older) = older {
            let first = tokio::time::timeout(Duration::from_secs(1), older)
                .await
                .unwrap()
                .unwrap();
            release_ok_lease(&engine, first.lease_id);
        }
        let next = pending.await.unwrap();
        assert!(!next.stood_in, "{case}");
        if case != "uncommitted" {
            assert_eq!(next.selected_node.node_key, key, "{case}");
        }
        release_ok_lease(&engine, next.lease_id);
        assert_eq!(engine.health().active_leases, 0);
        assert_eq!(engine.health().active_session_gates, 0);
    }
}

#[tokio::test]
async fn codex_history_spills_only_to_an_available_authorized_stand_in() {
    let (engine, req) = codex_gate_fixture(SessionOverflowPolicy::WaitThenSpill);
    let mut background = req.clone();
    background.request_id = "background".into();
    background.self_contained_responses = false;
    let holder = engine.acquire(background).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: holder.lease_id.clone(),
    });
    let next = engine.acquire(req).await.unwrap();
    assert!(next.stood_in && next.preserve_machine_home);
    assert_ne!(next.selected_node.node_key, holder.selected_node.node_key);
    eprintln!("Codex FIFO wait: {} ms", next.session_gate_wait_ms);
    assert!((3_000..7_000).contains(&next.session_gate_wait_ms));
    for lease_id in [next.lease_id, holder.lease_id] {
        engine.release(ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn codex_cancel_and_lost_stand_in_leave_the_holder_running() {
    let (engine, req) = codex_gate_fixture(SessionOverflowPolicy::WaitThenSpill);
    let mut background = req.clone();
    background.request_id = "background".into();
    let holder = engine.acquire(background).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: holder.lease_id.clone(),
    });
    let mut cancelled = req.clone();
    cancelled.request_id = "cancelled".into();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), engine.acquire(cancelled))
            .await
            .is_err()
    );
    let standby = engine
        .config_snapshot()
        .raw
        .nodes
        .iter()
        .find(|node| node.node_key != holder.selected_node.node_key)
        .unwrap()
        .node_key
        .clone();
    let lose_stand_in = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        engine.update_telemetry(TelemetryBatchRequest {
            source: TelemetrySource::Full,
            nodes: vec![NodeTelemetryUpdate {
                node_key: standby,
                schedulable: Some(false),
                ..Default::default()
            }],
        });
        tokio::time::sleep(Duration::from_millis(3_500)).await;
        engine.release(ReleaseRequest {
            lease_id: holder.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    };
    let (next, _) = tokio::join!(engine.acquire(req), lose_stand_in);
    let next = next.unwrap();
    assert_eq!(next.selected_node.node_key, holder.selected_node.node_key);
    assert!(!next.stood_in && next.session_gate_wait_ms >= 3_500);
    engine.release(ReleaseRequest {
        lease_id: next.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn codex_protected_waiters_stay_in_fifo_until_release() {
    async fn check(policy: SessionOverflowPolicy, configure: fn(&mut AcquireRequest, &NodeKey)) {
        let (engine, mut req) = codex_gate_fixture(policy);
        let mut background = req.clone();
        background.request_id = "background".into();
        let holder = engine.acquire(background).await.unwrap();
        engine.commit(CommitRequest {
            lease_id: holder.lease_id.clone(),
        });
        configure(&mut req, &holder.selected_node.node_key);
        let release = async {
            tokio::time::sleep(Duration::from_millis(3_600)).await;
            engine.release(ReleaseRequest {
                lease_id: holder.lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            });
        };
        let (next, _) = tokio::join!(engine.acquire(req), release);
        let next = next.unwrap();
        assert_eq!(next.selected_node.node_key, holder.selected_node.node_key);
        assert!(!next.stood_in && next.explain.slot_switch.is_none());
        assert!(next.session_gate_wait_ms >= 3_500);
        engine.release(ReleaseRequest {
            lease_id: next.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        assert_eq!(engine.health().active_session_gates, 0);
    }
    let wait = SessionOverflowPolicy::WaitThenSpill;
    tokio::join!(
        check(SessionOverflowPolicy::Strict, |_, _| {}),
        check(wait, |req, _| req.is_tool_continuation = true),
        check(wait, |req, _| req.self_contained_responses = false),
        check(wait, |req, holder| req.api_key_scope.allowed_node_keys =
            vec![holder.clone()]),
    );
}

#[tokio::test]
async fn claude_spill_reuses_stand_in_without_repeating_the_gate_wait() {
    let engine = build_two_node_engine();
    // The early spill after 3s exists for `SpillImmediately` pools only.
    let mut snap = engine.config_snapshot().raw.clone();
    snap.config_version = 2;
    snap.pools[0].session_overflow_policy = SessionOverflowPolicy::SpillImmediately;
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: 2,
                config_snapshot: snap,
            })
            .applied
    );
    let request = |id: &str| {
        let mut req = make_req(id, "pool_1", ModelFamily::Claude, "busy-session");
        req.min_config_version = 2;
        req
    };
    let release = |lease_id| {
        engine.release(ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    };
    let holder = engine.acquire(request("holder")).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: holder.lease_id.clone(),
    });
    let first = tokio::time::timeout(Duration::from_secs(4), engine.acquire(request("first")))
        .await
        .expect("a committed Claude turn should spill before the 5s gate timeout")
        .unwrap();
    assert!(first.stood_in);
    assert_ne!(first.selected_node.node_key, holder.selected_node.node_key);
    engine.commit(CommitRequest {
        lease_id: first.lease_id.clone(),
    });
    release(first.lease_id);

    let repeat = tokio::time::timeout(
        Duration::from_millis(500),
        engine.acquire(request("repeat")),
    )
    .await
    .expect("a free stand-in should be reused without another long wait")
    .unwrap();
    assert_eq!(repeat.selected_node.node_key, first.selected_node.node_key);
    assert_eq!(
        repeat.explain.affinity.why,
        Some(AffinityWhy::SessionStandInHit)
    );
    assert!(repeat.stood_in && repeat.preserve_machine_home);
    assert!(repeat.explain.slot_switch.is_some());
    release(repeat.lease_id);

    let mut excluded = request("excluded");
    excluded.exclude_nodes.push(first.selected_node.node_key);
    let mut continuation = request("tool");
    continuation.is_tool_continuation = true;
    let mut ahead = std::pin::pin!(engine.acquire(continuation));
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut ahead)
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(80), engine.acquire(request("behind")))
            .await
            .is_err()
    );
    release(holder.lease_id);
    let home = ahead.await.unwrap();
    assert_eq!(home.selected_node.node_key, holder.selected_node.node_key);
    assert!(!home.stood_in);
    engine.commit(CommitRequest {
        lease_id: home.lease_id.clone(),
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(80), engine.acquire(excluded))
            .await
            .is_err()
    );
    release(home.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn claude_early_spill_keeps_fifo_budget_when_standby_loses_eligibility() {
    let engine = build_two_node_engine();
    let request = |id: &str| make_req(id, "pool_1", ModelFamily::Claude, "changing-standby");
    let standby = engine.config_snapshot().raw.nodes[1].node_key.clone();
    let mut initial = request("holder");
    initial.exclude_nodes.push(standby.clone());
    let holder = engine.acquire(initial).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: holder.lease_id.clone(),
    });

    let mut waiting = std::pin::pin!(engine.acquire(request("waiter")));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiting)
            .await
            .is_err()
    );
    engine.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::Full,
        nodes: vec![NodeTelemetryUpdate {
            node_key: standby,
            model_allowlist: Some(Some(vec!["other-model".into()])),
            ..Default::default()
        }],
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(3_200), &mut waiting)
            .await
            .is_err()
    );
    engine.release(ReleaseRequest {
        lease_id: holder.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let next = waiting.await.unwrap();
    assert_eq!(next.selected_node.node_key, holder.selected_node.node_key);
    assert!(!next.stood_in);
    engine.release(ReleaseRequest {
        lease_id: next.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn committed_long_turn_overflows_session_gate_to_stand_in_and_strict_keeps_timeout() {
    let engine = build_two_node_engine();
    let mut snap = engine.config_snapshot().raw.clone();
    snap.config_version = 2;
    snap.pools[0].session_queue_timeout_ms = 60;
    snap.pools[0].session_overflow_policy = SessionOverflowPolicy::SpillImmediately;
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: 2,
                config_snapshot: snap.clone(),
            })
            .applied
    );

    let release_ok = |eng: &SchedulerEngine, lease_id: LeaseId| {
        eng.release(ReleaseRequest {
            lease_id,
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
    };

    // 1. Committed long-turn holder on vm1 -> waiter overflows to vm2 as stand-in without
    //    overwriting R1's L1 session pin or returning 429 session_queue_timeout.
    let sid_committed = "550e8400-e29b-41d4-a716-446655440101";
    let mut req1 = make_req("req_ovf_1", "pool_1", ModelFamily::Claude, sid_committed);
    req1.min_config_version = 2;
    let r1 = engine.acquire(req1).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: r1.lease_id.clone(),
    });

    let mut req2 = make_req("req_ovf_2", "pool_1", ModelFamily::Claude, sid_committed);
    req2.min_config_version = 2;
    let r2 = engine
        .acquire(req2)
        .await
        .expect("committed long turn must overflow waiter to stand-in slot instead of 429");
    assert_ne!(r2.selected_node.node_key, r1.selected_node.node_key);
    assert!(r2.stood_in, "overflow waiter must be marked stood_in=true");
    assert!(
        r2.preserve_machine_home,
        "overflow waiter must preserve L2 machine home"
    );
    assert!(r2.session_gate_wait_ms >= 40);
    engine.commit(CommitRequest {
        lease_id: r2.lease_id.clone(),
    });

    release_ok(&engine, r2.lease_id);
    release_ok(&engine, r1.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);

    // Follow-up turn on the same session must still hit R1's original L1 pinned_node!
    let mut req_after = make_req(
        "req_ovf_after",
        "pool_1",
        ModelFamily::Claude,
        sid_committed,
    );
    req_after.min_config_version = 2;
    let r_after = engine.acquire(req_after).await.unwrap();
    assert_eq!(
        r_after.selected_node.node_key, r1.selected_node.node_key,
        "overflow stand-in must never overwrite holder's L1 pinned_node"
    );
    assert_eq!(r_after.explain.affinity.why, Some(AffinityWhy::SessionHit));
    release_ok(&engine, r_after.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);

    // 2. Uncommitted holder -> waiter must NOT overflow early, still returns SessionQueueTimeout.
    let sid_uncommitted = "550e8400-e29b-41d4-a716-446655440102";
    let mut req3 = make_req("req_ovf_3", "pool_1", ModelFamily::Claude, sid_uncommitted);
    req3.min_config_version = 2;
    let r3 = engine.acquire(req3).await.unwrap();
    let mut req4 = make_req("req_ovf_4", "pool_1", ModelFamily::Claude, sid_uncommitted);
    req4.min_config_version = 2;
    let err_uncommitted = engine.acquire(req4).await.unwrap_err();
    assert_eq!(err_uncommitted.code(), ErrorCode::SessionQueueTimeout);
    release_ok(&engine, r3.lease_id);

    // 3. Strict pool -> even committed holder keeps strict serialization and returns SessionQueueTimeout.
    snap.config_version = 3;
    snap.pools[0].session_overflow_policy = SessionOverflowPolicy::Strict;
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: 3,
                config_snapshot: snap,
            })
            .applied
    );
    let sid_strict = "550e8400-e29b-41d4-a716-446655440103";
    let mut req5 = make_req("req_ovf_5", "pool_1", ModelFamily::Claude, sid_strict);
    req5.min_config_version = 3;
    let r5 = engine.acquire(req5).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: r5.lease_id.clone(),
    });
    let mut req6 = make_req("req_ovf_6", "pool_1", ModelFamily::Claude, sid_strict);
    req6.min_config_version = 3;
    let err_strict = engine.acquire(req6).await.unwrap_err();
    assert_eq!(err_strict.code(), ErrorCode::SessionQueueTimeout);
    release_ok(&engine, r5.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);
}

// ---------------------------------------------------------------------------------------------
// R4/R5 slot-switch queue: every switch entry waits out `slot_switch_enqueue_buffer_ms` before it
// becomes dispatchable, and waiting switch tickets use the StickyWait-style switch lane.
// ---------------------------------------------------------------------------------------------

fn release_ok_lease(eng: &SchedulerEngine, lease_id: LeaseId) {
    eng.release(ReleaseRequest {
        lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
}

fn resync_pool(engine: &SchedulerEngine, version: u64, edit: impl FnOnce(&mut PoolConfig)) {
    let mut snap = engine.config_snapshot().raw.clone();
    snap.config_version = version;
    edit(&mut snap.pools[0]);
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: version,
                config_snapshot: snap,
            })
            .applied
    );
}

fn switch_req(sid: &str, req_id: &str, version: u64) -> AcquireRequest {
    let mut next = make_req(req_id, "pool_1", ModelFamily::Claude, sid);
    next.attempt_no = 2;
    next.min_config_version = version;
    next
}

#[tokio::test]
async fn switch_enqueue_waits_buffer_before_dispatchable() {
    const BUFFER_MS: u64 = 80;
    let buffered = |engine: &SchedulerEngine| {
        resync_pool(engine, 2, |p| {
            p.slot_switch_enqueue_buffer_ms = BUFFER_MS;
            p.session_queue_timeout_ms = 60;
            p.session_overflow_policy = SessionOverflowPolicy::SpillImmediately;
        });
    };
    let first = |engine: Arc<SchedulerEngine>, sid: &'static str| async move {
        let mut req = make_req("req_sw_1", "pool_1", ModelFamily::Claude, sid);
        req.min_config_version = 2;
        let r = engine.acquire(req).await.unwrap();
        assert!(
            r.explain.slot_switch.is_none(),
            "a fresh acquire is not a slot switch"
        );
        r
    };

    // 1. Ban entry: a 5xx puts the old node under the 30s ban and the switch is buffered.
    let engine = build_two_node_engine();
    buffered(&engine);
    let sid = "550e8400-e29b-41d4-a716-446655440201";
    let r1 = first(Arc::clone(&engine), sid).await;
    let t = std::time::Instant::now();
    let sw = engine
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id.clone(),
            failure: FailureReport {
                http_status: 503,
                error_class: ErrorClass::Server5xx,
                ..Default::default()
            },
            next_attempt: switch_req(sid, "req_sw_1", 2),
        })
        .await
        .unwrap();
    assert!(
        t.elapsed() >= Duration::from_millis(BUFFER_MS),
        "ban switch must not be dispatched before the enqueue buffer"
    );
    assert_ne!(sw.selected_node.node_key, r1.selected_node.node_key);
    assert_eq!(
        engine
            .transient_ban_snapshot(r1.selected_node.node_key.as_str())
            .1,
        Some(TransientBanCause::Server5xx)
    );
    let info = sw.explain.slot_switch.clone().expect("switch explain");
    assert_eq!(info.cause, SlotSwitchCause::TransientBan);
    assert_eq!(info.buffer_ms, BUFFER_MS);
    assert_eq!(info.dispatchable_at_ms, info.entered_at_ms + BUFFER_MS);
    release_ok_lease(&engine, sw.lease_id);

    // 2. Cross-account 429 entry.
    let engine = build_two_node_engine();
    buffered(&engine);
    let sid = "550e8400-e29b-41d4-a716-446655440202";
    let r1 = first(Arc::clone(&engine), sid).await;
    let t = std::time::Instant::now();
    let sw = engine
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id.clone(),
            failure: FailureReport {
                http_status: 429,
                error_class: ErrorClass::RateLimit429,
                retry_after_sec: Some(60),
                ..Default::default()
            },
            next_attempt: switch_req(sid, "req_sw_1", 2),
        })
        .await
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(BUFFER_MS));
    assert_ne!(sw.selected_node.node_key, r1.selected_node.node_key);
    assert_eq!(
        sw.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::RateLimited)
    );
    release_ok_lease(&engine, sw.lease_id);

    // 3. Any other Try Loop switch (here a transport failure) is buffered too.
    let engine = build_two_node_engine();
    buffered(&engine);
    let sid = "550e8400-e29b-41d4-a716-446655440203";
    let r1 = first(Arc::clone(&engine), sid).await;
    let t = std::time::Instant::now();
    let sw = engine
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id.clone(),
            failure: FailureReport {
                http_status: 502,
                error_class: ErrorClass::Transport,
                ..Default::default()
            },
            next_attempt: switch_req(sid, "req_sw_1", 2),
        })
        .await
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(BUFFER_MS));
    assert_eq!(
        sw.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::Failover)
    );
    release_ok_lease(&engine, sw.lease_id);

    // 4. SessionGate overflow entry: the waiter overflows after the 60ms gate wait and then still
    //    waits out the buffer before it gets the stand-in slot.
    let engine = build_two_node_engine();
    buffered(&engine);
    let sid = "550e8400-e29b-41d4-a716-446655440204";
    let holder = first(Arc::clone(&engine), sid).await;
    engine.commit(CommitRequest {
        lease_id: holder.lease_id.clone(),
    });
    let mut req2 = make_req("req_sw_ovf", "pool_1", ModelFamily::Claude, sid);
    req2.min_config_version = 2;
    let t = std::time::Instant::now();
    let ovf = engine.acquire(req2).await.unwrap();
    assert!(ovf.stood_in);
    assert_ne!(ovf.selected_node.node_key, holder.selected_node.node_key);
    assert!(
        t.elapsed() >= Duration::from_millis(60 + BUFFER_MS),
        "overflow must wait the gate window and then the enqueue buffer"
    );
    assert_eq!(
        ovf.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::SessionGateOverflow)
    );
    release_ok_lease(&engine, ovf.lease_id);
    release_ok_lease(&engine, holder.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);

    // 5. A configured 0ms buffer still never switches instantly (treated as 1ms).
    let engine = build_two_node_engine();
    resync_pool(&engine, 2, |p| p.slot_switch_enqueue_buffer_ms = 0);
    let sid = "550e8400-e29b-41d4-a716-446655440205";
    let r1 = first(Arc::clone(&engine), sid).await;
    let sw = engine
        .switch(SwitchRequest {
            release_lease_id: r1.lease_id.clone(),
            failure: FailureReport {
                http_status: 502,
                error_class: ErrorClass::Transport,
                ..Default::default()
            },
            next_attempt: switch_req(sid, "req_sw_1", 2),
        })
        .await
        .unwrap();
    assert_eq!(
        sw.explain.slot_switch.as_ref().map(|s| s.buffer_ms),
        Some(1)
    );
    release_ok_lease(&engine, sw.lease_id);
}

/// Four single-seat Claude nodes; `vm2` is held by an unrelated lease so it is the only
/// seat-waitable node, and every switch failure cools its own node for 60s (beyond the
/// recovery window).
fn build_single_seat_engine() -> Arc<SchedulerEngine> {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let node = |id: &str| BackendNodeConfig {
        node_key: CompactString::from(format!("claude_vm:{id}")),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: Some(CompactString::const_new("max_20x")),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 8,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 1,
            max_sessions: 16,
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
    let member = |id: &str, order: i32| PoolMemberConfig {
        node_key: CompactString::from(format!("claude_vm:{id}")),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    };
    let ids = ["vm1", "vm2", "vm3", "vm4"];
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_1"),
                provider_scope: ProviderScope::Anthropic,
                queue_wait_ms: 300,
                queue_max: 1,
                sticky_max_waiting: 1,
                sticky_wait_timeout_ms: 5_000,
                members: ids
                    .iter()
                    .enumerate()
                    .map(|(i, id)| member(id, i as i32 + 1))
                    .collect(),
                ..Default::default()
            }],
            nodes: ids.iter().map(|id| node(id)).collect(),
            ..Default::default()
        },
        ..Default::default()
    });
    engine
}

#[tokio::test]
async fn switch_queue_lane_caps_at_sticky_max_waiting_and_overflows_to_capacity_queue() {
    let engine = build_single_seat_engine();
    let acquire_on = |engine: Arc<SchedulerEngine>, sid: &'static str| async move {
        engine
            .acquire(make_req(
                &format!("req_{sid}"),
                "pool_1",
                ModelFamily::Claude,
                sid,
            ))
            .await
            .unwrap()
    };
    let leases = [
        acquire_on(Arc::clone(&engine), "sess-lane-a").await,
        acquire_on(Arc::clone(&engine), "sess-lane-b").await,
        acquire_on(Arc::clone(&engine), "sess-lane-c").await,
        acquire_on(Arc::clone(&engine), "sess-lane-d").await,
    ];
    let mut nodes: Vec<_> = leases
        .iter()
        .map(|l| l.selected_node.node_key.clone())
        .collect();
    nodes.sort();
    nodes.dedup();
    assert_eq!(nodes.len(), 4, "each single-seat node holds one lease");
    let switch_429 = |engine: Arc<SchedulerEngine>, lease: LeaseId, sid: &'static str| async move {
        let mut next = make_req(&format!("req_{sid}"), "pool_1", ModelFamily::Claude, sid);
        next.attempt_no = 2;
        engine
            .switch(SwitchRequest {
                release_lease_id: lease,
                failure: FailureReport {
                    http_status: 429,
                    error_class: ErrorClass::RateLimit429,
                    retry_after_sec: Some(60),
                    ..Default::default()
                },
                next_attempt: next,
            })
            .await
    };
    let wait_depths = |engine: Arc<SchedulerEngine>, switch_lane: u32, queue: u32| async move {
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine.pool_switch_queue_depth("pool_1") != switch_lane
                || engine.pool_queue_depth("pool_1") != queue
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("queue depths reached");
    };

    // a: switch lane (sticky_max_waiting = 1).
    let ha = tokio::spawn(switch_429(
        Arc::clone(&engine),
        leases[0].lease_id.clone(),
        "sess-lane-a",
    ));
    wait_depths(Arc::clone(&engine), 1, 0).await;
    // c: switch lane full -> falls back to the regular capacity lane (queue_max = 1, 300ms).
    let t_c = std::time::Instant::now();
    let hc = tokio::spawn(switch_429(
        Arc::clone(&engine),
        leases[2].lease_id.clone(),
        "sess-lane-c",
    ));
    wait_depths(Arc::clone(&engine), 1, 1).await;
    // d: both lanes full -> 429 pool_queue_full.
    let err_d = switch_429(
        Arc::clone(&engine),
        leases[3].lease_id.clone(),
        "sess-lane-d",
    )
    .await
    .unwrap_err();
    assert_eq!(err_d.code(), ErrorCode::PoolQueueFull);

    // Releasing vm2 hands its seat to the first ticket in line: a, in the switch lane.
    release_ok_lease(&engine, leases[1].lease_id.clone());
    let a = tokio::time::timeout(Duration::from_secs(2), ha)
        .await
        .expect("switch ticket wakes on release")
        .unwrap()
        .unwrap();
    assert_eq!(a.selected_node.node_key, leases[1].selected_node.node_key);
    assert_eq!(
        a.explain.slot_switch.as_ref().map(|s| s.cause),
        Some(SlotSwitchCause::RateLimited)
    );
    assert_eq!(engine.pool_switch_queue_depth("pool_1"), 0);

    // c times out on the regular wait (not rejected as queue-full).
    let err_c = hc.await.unwrap().unwrap_err();
    assert_eq!(err_c.code(), ErrorCode::PoolExhausted);
    assert!(t_c.elapsed() >= Duration::from_millis(300));
    assert_eq!(engine.pool_switch_queue_depth("pool_1"), 0);
    assert_eq!(engine.pool_queue_depth("pool_1"), 0);
    release_ok_lease(&engine, a.lease_id);
    assert_eq!(engine.health().active_leases, 0);
}

/// Decision 4: a switch ticket is looking for any servable node, not waiting for its old one,
/// so in the switch lane it waits the regular queue wait (`queue_wait_ms` here), never the
/// pool's `sticky_wait_timeout_ms`.
#[tokio::test]
async fn switch_lane_wait_never_exceeds_regular_queue_wait() {
    // queue_wait_ms = 300, sticky_wait_timeout_ms = 5_000, sticky_max_waiting = 1.
    let engine = build_single_seat_engine();
    let mut leases = Vec::new();
    for sid in ["sess-w-a", "sess-w-b", "sess-w-c", "sess-w-d"] {
        leases.push(
            engine
                .acquire(make_req(
                    &format!("req_{sid}"),
                    "pool_1",
                    ModelFamily::Claude,
                    sid,
                ))
                .await
                .unwrap(),
        );
    }
    let mut next = make_req("req_sess-w-a", "pool_1", ModelFamily::Claude, "sess-w-a");
    next.attempt_no = 2;
    let t0 = std::time::Instant::now();
    let hs = tokio::spawn({
        let engine = Arc::clone(&engine);
        let lease = leases[0].lease_id.clone();
        async move {
            engine
                .switch(SwitchRequest {
                    release_lease_id: lease,
                    failure: FailureReport {
                        http_status: 429,
                        error_class: ErrorClass::RateLimit429,
                        retry_after_sec: Some(60),
                        ..Default::default()
                    },
                    next_attempt: next,
                })
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while engine.pool_switch_queue_depth("pool_1") != 1 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the switch ticket enters the switch lane");
    assert_eq!(engine.pool_queue_depth("pool_1"), 0);

    // No seat frees up: the switch ticket gives up after the regular wait, well before 5s.
    let res = tokio::time::timeout(Duration::from_secs(2), hs)
        .await
        .expect("a switch-lane ticket must not wait sticky_wait_timeout_ms")
        .unwrap();
    let elapsed = t0.elapsed();
    match res {
        Err(ScheduleError::PoolExhausted { explain, .. }) => {
            assert_eq!(explain.queue_kind, Some(QueueKind::Switch))
        }
        other => panic!("expected PoolExhausted from the switch lane, got {other:?}"),
    }
    assert!(
        elapsed >= Duration::from_millis(300),
        "still waits the regular queue wait, got {elapsed:?}"
    );
    assert_eq!(engine.pool_switch_queue_depth("pool_1"), 0);
    for l in &leases[1..] {
        release_ok_lease(&engine, l.lease_id.clone());
    }
    assert_eq!(engine.health().active_leases, 0);
}

/// R9: `queue_kind` names the pool admission queue the request waited in; it is absent when the
/// request never queued (immediate grant, or rejected as `pool_queue_full`).
#[tokio::test]
async fn explain_queue_kind_reports_capacity_and_switch_waits() {
    let engine = build_single_seat_engine();
    let acquire_on = |engine: Arc<SchedulerEngine>, sid: &'static str| async move {
        engine
            .acquire(make_req(
                &format!("req_{sid}"),
                "pool_1",
                ModelFamily::Claude,
                sid,
            ))
            .await
    };
    let wait_depths = |engine: Arc<SchedulerEngine>, switch_lane: u32, queue: u32| async move {
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine.pool_switch_queue_depth("pool_1") != switch_lane
                || engine.pool_queue_depth("pool_1") != queue
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("queue depths reached");
    };
    let mut leases = Vec::new();
    for sid in ["sess-k-a", "sess-k-b", "sess-k-c", "sess-k-d"] {
        let l = acquire_on(Arc::clone(&engine), sid).await.unwrap();
        assert_eq!(l.explain.queue_kind, None, "granted without queueing");
        leases.push(l);
    }

    // Capacity: every seat is taken, so a new session waits in the regular lane ...
    let he = tokio::spawn(acquire_on(Arc::clone(&engine), "sess-k-e"));
    wait_depths(Arc::clone(&engine), 0, 1).await;
    // ... and with that lane full (queue_max = 1) the next one is rejected without queueing.
    match acquire_on(Arc::clone(&engine), "sess-k-f").await {
        Err(ScheduleError::PoolQueueFull { explain }) => assert_eq!(explain.queue_kind, None),
        other => panic!("expected PoolQueueFull, got {other:?}"),
    }
    release_ok_lease(&engine, leases[0].lease_id.clone());
    let e = he.await.unwrap().unwrap();
    assert_eq!(e.explain.affinity.why, Some(AffinityWhy::PoolFullQueueWake));
    assert_eq!(e.explain.queue_kind, Some(QueueKind::Capacity));

    // A capacity wait that times out still reports the queue it waited in.
    match acquire_on(Arc::clone(&engine), "sess-k-g").await {
        Err(ScheduleError::PoolExhausted { explain, .. }) => {
            assert_eq!(explain.queue_kind, Some(QueueKind::Capacity))
        }
        other => panic!("expected PoolExhausted after the 300ms wait, got {other:?}"),
    }

    // Switch: a cross-account 429 switch waits in the switch lane for the next free seat.
    let mut next = make_req("req_sess-k-b", "pool_1", ModelFamily::Claude, "sess-k-b");
    next.attempt_no = 2;
    let hs = tokio::spawn({
        let engine = Arc::clone(&engine);
        let lease = leases[1].lease_id.clone();
        async move {
            engine
                .switch(SwitchRequest {
                    release_lease_id: lease,
                    failure: FailureReport {
                        http_status: 429,
                        error_class: ErrorClass::RateLimit429,
                        retry_after_sec: Some(60),
                        ..Default::default()
                    },
                    next_attempt: next,
                })
                .await
        }
    });
    wait_depths(Arc::clone(&engine), 1, 0).await;
    release_ok_lease(&engine, e.lease_id);
    let s = tokio::time::timeout(Duration::from_secs(2), hs)
        .await
        .expect("switch ticket wakes on release")
        .unwrap()
        .unwrap();
    assert_eq!(s.explain.queue_kind, Some(QueueKind::Switch));
    assert_eq!(
        s.explain.slot_switch.as_ref().map(|x| x.cause),
        Some(SlotSwitchCause::RateLimited)
    );
    for lid in [
        s.lease_id,
        leases[2].lease_id.clone(),
        leases[3].lease_id.clone(),
    ] {
        release_ok_lease(&engine, lid);
    }
    assert_eq!(engine.health().active_leases, 0);

    // Every node already tried by this request and full: nothing is admitted until the tried
    // set is cleared, and then only full seats remain -> still a capacity wait.
    let engine = build_single_seat_engine();
    let mut held = Vec::new();
    for sid in ["sess-t-a", "sess-t-b", "sess-t-c", "sess-t-d"] {
        held.push(acquire_on(Arc::clone(&engine), sid).await.unwrap());
    }
    let mut retry = make_req("req_sess-t-e", "pool_1", ModelFamily::Claude, "sess-t-e");
    retry.attempt_no = 2;
    retry.transient_tried_nodes = held
        .iter()
        .map(|l| l.selected_node.node_key.clone())
        .collect();
    let ht = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.acquire(retry).await }
    });
    wait_depths(Arc::clone(&engine), 0, 1).await;
    release_ok_lease(&engine, held[0].lease_id.clone());
    let t = ht.await.unwrap().unwrap();
    assert_eq!(t.explain.queue_kind, Some(QueueKind::Capacity));
    release_ok_lease(&engine, t.lease_id);
    for l in &held[1..] {
        release_ok_lease(&engine, l.lease_id.clone());
    }
    assert_eq!(engine.health().active_leases, 0);
}

#[tokio::test]
async fn distinct_api_keys_sharing_same_session_id_do_not_collide_in_gate_or_sticky() {
    let engine = build_two_node_engine();
    let shared_sid = "default";

    let mut req_a1 = make_req("req_alpha_1", "pool_1", ModelFamily::Claude, shared_sid);
    req_a1.api_key_scope.api_key_id = CompactString::const_new("key_alpha");
    let lease_a1 = engine.acquire(req_a1).await.unwrap();

    // A second tenant using a DIFFERENT api_key_id with the EXACT SAME raw session_id ("default")
    // MUST acquire concurrently without blocking on key_alpha's SessionGate.
    let mut req_b1 = make_req("req_beta_1", "pool_1", ModelFamily::Claude, shared_sid);
    req_b1.api_key_scope.api_key_id = CompactString::const_new("key_beta");
    let lease_b1 = tokio::time::timeout(Duration::from_millis(200), engine.acquire(req_b1))
        .await
        .expect("distinct api_key_id must not block on another tenant's SessionGate")
        .unwrap();
    assert_eq!(lease_b1.session_gate_wait_ms, 0);
    assert_ne!(
        lease_a1.selected_node.node_key,
        lease_b1.selected_node.node_key
    );

    release_ok_lease(&engine, lease_a1.lease_id.clone());
    release_ok_lease(&engine, lease_b1.lease_id.clone());

    // Follow-up turns for each API key MUST stick independently to their own L1 pinned node.
    let mut req_a2 = make_req("req_alpha_2", "pool_1", ModelFamily::Claude, shared_sid);
    req_a2.api_key_scope.api_key_id = CompactString::const_new("key_alpha");
    let lease_a2 = engine.acquire(req_a2).await.unwrap();
    assert_eq!(
        lease_a2.selected_node.node_key,
        lease_a1.selected_node.node_key
    );

    let mut req_b2 = make_req("req_beta_2", "pool_1", ModelFamily::Claude, shared_sid);
    req_b2.api_key_scope.api_key_id = CompactString::const_new("key_beta");
    let lease_b2 = engine.acquire(req_b2).await.unwrap();
    assert_eq!(
        lease_b2.selected_node.node_key,
        lease_b1.selected_node.node_key
    );

    release_ok_lease(&engine, lease_a2.lease_id);
    release_ok_lease(&engine, lease_b2.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn claude_tool_continuation_waits_for_long_holder_past_session_queue_timeout() {
    let engine = build_two_node_engine();
    resync_pool(&engine, 2, |p| {
        p.session_queue_timeout_ms = 80;
        p.session_overflow_policy = SessionOverflowPolicy::Strict;
    });

    // Claude tool_result continuation waits for its in-flight long turn instead of 429.
    let sid = "550e8400-e29b-41d4-a716-446655440901";
    let mut holder_req = make_req("req_tc_holder", "pool_1", ModelFamily::Claude, sid);
    holder_req.min_config_version = 2;
    let holder = engine.acquire(holder_req).await.unwrap();

    let mut waiter_req = make_req("req_tc_waiter", "pool_1", ModelFamily::Claude, sid);
    waiter_req.min_config_version = 2;
    waiter_req.is_tool_continuation = true;
    waiter_req.has_trailing_tool_results = true;
    waiter_req.max_wait_ms = Some(1_500);
    let started = std::time::Instant::now();
    let waiter = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.acquire(waiter_req).await }
    });
    tokio::time::sleep(Duration::from_millis(220)).await;
    release_ok_lease(&engine, holder.lease_id);
    let waiter_lease = waiter
        .await
        .unwrap()
        .expect("tool continuation must wait for the active turn, not time out at 80ms");
    assert!(started.elapsed() >= Duration::from_millis(200));
    release_ok_lease(&engine, waiter_lease.lease_id);

    // Caller deadline still bounds the wait: an expired/zero budget never queues.
    let mut holder_zero_req = make_req("req_tc_holder_zero", "pool_1", ModelFamily::Claude, sid);
    holder_zero_req.min_config_version = 2;
    let holder_zero = engine.acquire(holder_zero_req).await.unwrap();
    let mut zero_req = make_req("req_tc_zero", "pool_1", ModelFamily::Claude, sid);
    zero_req.min_config_version = 2;
    zero_req.is_tool_continuation = true;
    zero_req.has_trailing_tool_results = true;
    zero_req.max_wait_ms = Some(0);
    let started_zero = std::time::Instant::now();
    let err = engine
        .acquire(zero_req)
        .await
        .expect_err("max_wait_ms=0 must not enqueue or extend the caller deadline");
    assert_eq!(err.code(), ErrorCode::SessionQueueTimeout);
    assert!(started_zero.elapsed() < Duration::from_millis(50));
    release_ok_lease(&engine, holder_zero.lease_id);

    // A finite budget shorter than holder release still times out at the caller deadline.
    let mut holder_bounded_req =
        make_req("req_tc_holder_bounded", "pool_1", ModelFamily::Claude, sid);
    holder_bounded_req.min_config_version = 2;
    let holder_bounded = engine.acquire(holder_bounded_req).await.unwrap();
    let mut bounded_req = make_req("req_tc_bounded", "pool_1", ModelFamily::Claude, sid);
    bounded_req.min_config_version = 2;
    bounded_req.is_tool_continuation = true;
    bounded_req.has_trailing_tool_results = true;
    bounded_req.max_wait_ms = Some(120);
    let started_bounded = std::time::Instant::now();
    let err = engine
        .acquire(bounded_req)
        .await
        .expect_err("tool continuation must not outlive max_wait_ms");
    assert_eq!(err.code(), ErrorCode::SessionQueueTimeout);
    assert!(started_bounded.elapsed() >= Duration::from_millis(100));
    assert!(started_bounded.elapsed() < Duration::from_millis(300));
    release_ok_lease(&engine, holder_bounded.lease_id);

    // A non-tool request keeps the configured short queue timeout.
    let sid2 = "550e8400-e29b-41d4-a716-446655440902";
    let mut holder2_req = make_req("req_tc_holder2", "pool_1", ModelFamily::Claude, sid2);
    holder2_req.min_config_version = 2;
    let holder2 = engine.acquire(holder2_req).await.unwrap();
    let mut normal_req = make_req("req_tc_normal", "pool_1", ModelFamily::Claude, sid2);
    normal_req.min_config_version = 2;
    let err = engine
        .acquire(normal_req)
        .await
        .expect_err("non-tool waiter must still obey session_queue_timeout_ms");
    assert_eq!(err.code(), ErrorCode::SessionQueueTimeout);
    release_ok_lease(&engine, holder2.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn claude_previous_response_id_without_trailing_tool_result_keeps_session_queue_timeout() {
    let engine = build_two_node_engine();
    resync_pool(&engine, 2, |p| {
        p.session_queue_timeout_ms = 80;
        p.session_overflow_policy = SessionOverflowPolicy::Strict;
    });

    // A plain-text follow-up with previous_response_id is still a tool-continuation for
    // affinity, but it has no trailing tool_result and must keep the normal queue timeout.
    let sid = "550e8400-e29b-41d4-a716-446655440903";
    let mut holder_req = make_req("req_prev_holder", "pool_1", ModelFamily::Claude, sid);
    holder_req.min_config_version = 2;
    let holder = engine.acquire(holder_req).await.unwrap();

    let mut waiter_req = make_req("req_prev_waiter", "pool_1", ModelFamily::Claude, sid);
    waiter_req.min_config_version = 2;
    waiter_req.is_tool_continuation = true;
    waiter_req.has_trailing_tool_results = false;
    waiter_req.max_wait_ms = Some(400);
    let started = std::time::Instant::now();
    let err = engine
        .acquire(waiter_req)
        .await
        .expect_err("plain-text previous_response_id must not widen the queue timeout");
    let elapsed = started.elapsed();
    assert_eq!(err.code(), ErrorCode::SessionQueueTimeout);
    assert!(elapsed >= Duration::from_millis(60));
    assert!(elapsed < Duration::from_millis(250));
    release_ok_lease(&engine, holder.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);
}

#[tokio::test]
async fn claude_tool_continuation_overflow_fallback_keeps_gate_deadline_without_caller_budget() {
    let engine = build_two_node_engine();
    let mut snap = engine.config_snapshot().raw.clone();
    snap.config_version = 2;
    snap.anthropic_quota = Some(AnthropicQuotaPolicy::default());
    snap.pools[0].session_queue_timeout_ms = 60_000;
    snap.pools[0].session_overflow_policy = SessionOverflowPolicy::SpillImmediately;
    assert!(
        engine
            .sync_config(ConfigSyncRequest {
                config_version: 2,
                config_snapshot: snap,
            })
            .applied
    );
    let standby = engine.config_snapshot().raw.nodes[1].node_key.clone();
    engine.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![NodeTelemetryUpdate {
            node_key: standby,
            quota_util_5h_pct: Some(100.0),
            ..Default::default()
        }],
    });

    // No caller deadline: after the 15s overflow attempt fails on the quota-exhausted
    // stand-in, the continuation must fall back to the remaining SessionGate deadline
    // instead of treating the absent caller deadline as zero budget.
    let sid = "550e8400-e29b-41d4-a716-446655440904";
    let mut holder_req = make_req("req_ovf_tc_holder", "pool_1", ModelFamily::Claude, sid);
    holder_req.min_config_version = 2;
    let holder = engine.acquire(holder_req).await.unwrap();
    engine.commit(CommitRequest {
        lease_id: holder.lease_id.clone(),
    });

    let mut waiter_req = make_req("req_ovf_tc_waiter", "pool_1", ModelFamily::Claude, sid);
    waiter_req.min_config_version = 2;
    waiter_req.is_tool_continuation = true;
    waiter_req.has_trailing_tool_results = true;
    let waiter = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.acquire(waiter_req).await }
    });
    tokio::time::sleep(Duration::from_millis(16_000)).await;
    release_ok_lease(&engine, holder.lease_id);
    let waiter_lease = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .expect("overflow fallback must keep waiting for the FIFO holder")
        .unwrap()
        .expect("overflow fallback must use the remaining gate deadline");
    assert_eq!(
        waiter_lease.selected_node.node_key,
        holder.selected_node.node_key
    );
    release_ok_lease(&engine, waiter_lease.lease_id);
    assert_eq!(engine.health().active_session_gates, 0);
}
