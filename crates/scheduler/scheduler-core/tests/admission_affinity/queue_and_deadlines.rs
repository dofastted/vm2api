use super::fixtures::*;
use compact_str::CompactString;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;
use std::time::Duration;

pub(crate) async fn queue_recovery_wait_wakes_via_cooldown_heap_and_clears_transient_tried_while_preserving_hard_excludes()
 {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    let pool = PoolConfig {
        id: CompactString::const_new("pool_q_rec"),
        queue_max: 8,
        queue_wait_ms: 2_500,
        recovery_wait_ms: 2_500,
        members: vec![
            member_cfg("api_endpoint:ep1", NodeType::ApiEndpoint, "ep1", 1),
            member_cfg("api_endpoint:ep2", NodeType::ApiEndpoint, "ep2", 2),
        ],
        ..Default::default()
    };
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_q"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![
                node_cfg(
                    "api_endpoint:ep1",
                    NodeType::ApiEndpoint,
                    "ep1",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
                node_cfg(
                    "api_endpoint:ep2",
                    NodeType::ApiEndpoint,
                    "ep2",
                    Provider::Anthropic,
                    5,
                    2,
                    4,
                ),
            ],
            ..Default::default()
        },
        ..Default::default()
    });

    // Put both ep1 and ep2 into 1s 429 cooldown (`until = 101_000`).
    for (i, expected_nk) in ["api_endpoint:ep1", "api_endpoint:ep2"]
        .into_iter()
        .enumerate()
    {
        let l = eng
            .acquire(base_req(
                &format!("seed-{i}"),
                "pool_q_rec",
                "claude-sonnet-4",
                ModelFamily::Claude,
                &format!("s-seed-{i}"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(l.selected_node.node_key, expected_nk);
        eng.release(ReleaseRequest {
            lease_id: l.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(429),
            error_class: Some(ErrorClass::RateLimit429),
            error_signature: Some("rate_limit_error".to_owned()),
            error_message: None,
            retry_after_sec: Some(1),
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });
    }

    // Request carries ep1 in hard `exclude_nodes` and ep2 in `transient_tried_nodes`.
    // When both are in 429 cooldown, request enters queue wait; upon recovery wake,
    // `transient_tried_nodes` clears so ep2 is chosen, while hard-excluded ep1 stays skipped.
    let mut wait_req = base_req(
        "req_wait_rec",
        "pool_q_rec",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_wait_rec",
        None,
    );
    wait_req.exclude_nodes = vec![CompactString::const_new("api_endpoint:ep1")];
    wait_req.transient_tried_nodes = vec![CompactString::const_new("api_endpoint:ep2")];

    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move { eng.acquire(wait_req).await }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(eng.live_snapshot().pools[0].queue_depth, 1);

    clock.advance_ms(1_100);
    eng.update_telemetry(TelemetryBatchRequest {
        source: TelemetrySource::DataPlane,
        nodes: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("api_endpoint:ep1"),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("api_endpoint:ep2"),
                ..Default::default()
            },
        ],
    });

    let acq = waiter
        .await
        .unwrap()
        .expect("waiter must recover via queue");
    assert_eq!(acq.selected_node.node_key, "api_endpoint:ep2");
    assert_eq!(
        acq.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    release_ok(&eng, &acq.lease_id);
}

/// #3755 RecoveryWait: a request whose only way forward is a cooldown about to end waits in the
/// recovery queue and is woken by the `CooldownWakeupHeap` alone (no release, telemetry or unrest
/// event); R9 reports `queue_kind = recovery`.
pub(crate) async fn recovery_wait_wakes_on_cooldown_expiry() {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_qk"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_qk"),
                queue_max: 8,
                queue_wait_ms: 2_500,
                recovery_wait_ms: 2_500,
                members: vec![member_cfg(
                    "api_endpoint:ep1",
                    NodeType::ApiEndpoint,
                    "ep1",
                    1,
                )],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "api_endpoint:ep1",
                NodeType::ApiEndpoint,
                "ep1",
                Provider::Anthropic,
                10,
                2,
                4,
            )],
            ..Default::default()
        },
        ..Default::default()
    });
    let l = eng
        .acquire(base_req(
            "seed",
            "pool_qk",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-seed",
            None,
        ))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: l.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: Some("rate_limit_error".to_owned()),
        retry_after_sec: Some(1),
        ..Default::default()
    });

    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move {
            eng.acquire(base_req(
                "req_qk",
                "pool_qk",
                "claude-sonnet-4",
                ModelFamily::Claude,
                "s_qk",
                None,
            ))
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!waiter.is_finished());
    assert_eq!(eng.live_snapshot().pools[0].queue_depth, 1);
    // Only the clock moves past the cooldown: the heap's own timer must wake the ticket.
    clock.advance_ms(1_100);
    let acq = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("woken by the cooldown heap")
        .unwrap()
        .expect("waiter recovers via queue");
    assert_eq!(acq.selected_node.node_key, "api_endpoint:ep1");
    assert_eq!(
        acq.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    assert_eq!(acq.explain.queue_kind, Some(QueueKind::Recovery));
    release_ok(&eng, &acq.lease_id);
}

pub(crate) async fn handoff_pool_orders_waiters_by_tier_band_role_reset_and_enforces_band0_stage1_with_aging_promotion()
 {
    // Part A: Strict `(restricted_band ASC, member_role ASC, weight_tier DESC, Auto7dReset soonest)` ordering.
    let eng_rank = SchedulerEngine::new(EngineOptions::default());
    let mut stdby = member_cfg("claude_vm:stdby_t10", NodeType::ClaudeVm, "stdby_t10", 2);
    stdby.member_role = MemberRole::Standby;
    eng_rank.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_rank"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_rank"),
                members: vec![
                    member_cfg("claude_vm:b1_t10", NodeType::ClaudeVm, "b1_t10", 1),
                    stdby,
                    member_cfg("claude_vm:act_t5", NodeType::ClaudeVm, "act_t5", 3),
                    member_cfg("claude_vm:act_t10", NodeType::ClaudeVm, "act_t10", 4),
                ],
                ..Default::default()
            }],
            nodes: vec![
                node_cfg(
                    "claude_vm:b1_t10",
                    NodeType::ClaudeVm,
                    "b1_t10",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
                node_cfg(
                    "claude_vm:stdby_t10",
                    NodeType::ClaudeVm,
                    "stdby_t10",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
                node_cfg(
                    "claude_vm:act_t5",
                    NodeType::ClaudeVm,
                    "act_t5",
                    Provider::Anthropic,
                    5,
                    2,
                    4,
                ),
                node_cfg(
                    "claude_vm:act_t10",
                    NodeType::ClaudeVm,
                    "act_t10",
                    Provider::Anthropic,
                    10,
                    2,
                    4,
                ),
            ],
            ..Default::default()
        },
        initial_telemetry: vec![NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:b1_t10"),
            quota_util_5h_pct: Some(88.0),
            ..Default::default()
        }],
        ..Default::default()
    });

    let acq_rank = eng_rank
        .acquire(base_req(
            "r_rank",
            "pool_rank",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_rank",
            None,
        ))
        .await
        .unwrap();
    let order_keys: Vec<&str> = acq_rank
        .explain
        .order
        .iter()
        .map(|o| o.node.as_str())
        .collect();
    assert_eq!(
        order_keys,
        vec![
            "claude_vm:act_t10",
            "claude_vm:act_t5",
            "claude_vm:stdby_t10",
            "claude_vm:b1_t10",
        ]
    );
    release_ok(&eng_rank, &acq_rank.lease_id);

    // Part B: `Auto7dReset` + `SoonestWindowReset` picks node resetting sooner.
    let mut n_late = node_cfg(
        "claude_vm:n_late",
        NodeType::ClaudeVm,
        "n_late",
        Provider::Anthropic,
        10,
        2,
        4,
    );
    n_late.weight_tier_mode = WeightTierMode::Auto7dReset;
    let mut n_soon = node_cfg(
        "claude_vm:n_soon",
        NodeType::ClaudeVm,
        "n_soon",
        Provider::Anthropic,
        10,
        2,
        4,
    );
    n_soon.weight_tier_mode = WeightTierMode::Auto7dReset;
    let now_wall = scheduler_core::now_ms();
    let eng_7d = SchedulerEngine::new(EngineOptions::default());
    eng_7d.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_7d"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_7d"),
                members: vec![
                    member_cfg("claude_vm:n_late", NodeType::ClaudeVm, "n_late", 1),
                    member_cfg("claude_vm:n_soon", NodeType::ClaudeVm, "n_soon", 2),
                ],
                ..Default::default()
            }],
            nodes: vec![n_late, n_soon],
            ..Default::default()
        },
        initial_telemetry: vec![
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_late"),
                quota_reset_7d_at_ms: Some(Some(now_wall + 5 * 86_400_000)),
                ..Default::default()
            },
            NodeTelemetryUpdate {
                node_key: CompactString::const_new("claude_vm:n_soon"),
                quota_reset_7d_at_ms: Some(Some(now_wall + 3_600_000)),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    let acq_7d = eng_7d
        .acquire(base_req(
            "r_7d",
            "pool_7d",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_7d",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(acq_7d.selected_node.node_key, "claude_vm:n_soon");
    release_ok(&eng_7d, &acq_7d.lease_id);

    // Part C: `PoolAdmissionQueue` 5s aging promotion lets aged Normal beat newer Continuing.
    let clock = Arc::new(scheduler_core::ManualClock::new(1_000_000));
    let eng_age = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    eng_age.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_age"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_age"),
                queue_max: 8,
                queue_wait_ms: 3_000,
                recovery_wait_ms: 3_000,
                // Both waiters belong in the pool queue, not in the busy wait of one node.
                session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
                members: vec![member_cfg("claude_vm:age1", NodeType::ClaudeVm, "age1", 1)],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "claude_vm:age1",
                NodeType::ClaudeVm,
                "age1",
                Provider::Anthropic,
                10,
                1,
                4,
            )],
            ..Default::default()
        },
        ..Default::default()
    });

    // Seed continuing session pin for `s_cont`, then hold the single concurrency slot.
    let seed = eng_age
        .acquire(base_req(
            "seed_cont",
            "pool_age",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_cont",
            None,
        ))
        .await
        .unwrap();
    eng_age.commit(CommitRequest {
        lease_id: seed.lease_id.clone(),
    });
    release_ok(&eng_age, &seed.lease_id);

    let holder = eng_age
        .acquire(base_req(
            "hold",
            "pool_age",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_hold",
            None,
        ))
        .await
        .unwrap();

    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
    let w_norm = tokio::spawn({
        let eng = Arc::clone(&eng_age);
        let tx = wake_tx.clone();
        async move {
            let acq = eng
                .acquire(base_req(
                    "w_norm",
                    "pool_age",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    "s_norm",
                    None,
                ))
                .await
                .unwrap();
            let _ = tx.send("normal");
            acq
        }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    clock.advance_ms(5_100);
    let w_cont = tokio::spawn({
        let eng = Arc::clone(&eng_age);
        let tx = wake_tx;
        async move {
            let acq = eng
                .acquire(base_req(
                    "w_cont",
                    "pool_age",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    "s_cont",
                    None,
                ))
                .await
                .unwrap();
            let _ = tx.send("continuing");
            acq
        }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(eng_age.live_snapshot().pools[0].queue_depth, 2);

    release_ok(&eng_age, &holder.lease_id);
    let first = wake_rx.recv().await.unwrap();
    assert_eq!(
        first, "normal",
        "Normal ticket aged >= 5,000ms must outrank newer Continuing ticket on handoff"
    );
    let norm_acq = w_norm.await.unwrap();
    release_ok(&eng_age, &norm_acq.lease_id);
    let second = wake_rx.recv().await.unwrap();
    assert_eq!(second, "continuing");
    let cont_acq = w_cont.await.unwrap();
    release_ok(&eng_age, &cont_acq.lease_id);
}

pub(crate) async fn joint_pool_queue_delivers_fallback_slot_when_origin_ticket_closes() {
    let mut origin = escape_pool("p_origin", &[("claude_vm:n1", "n1")]);
    origin.queue_max = 4;
    origin.queue_wait_ms = 2_000;
    origin.fallback_pool_id = Some(CompactString::const_new("p_fb"));

    let mut fb = escape_pool("p_fb", &[("claude_vm:n2", "n2")]);
    fb.queue_max = 4;
    fb.queue_wait_ms = 2_000;

    let eng = Arc::new(boot_escape_engine(
        vec![origin, fb],
        vec![
            node_cfg(
                "claude_vm:n1",
                NodeType::ClaudeVm,
                "n1",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
            node_cfg(
                "claude_vm:n2",
                NodeType::ClaudeVm,
                "n2",
                Provider::Anthropic,
                8,
                1,
                1,
            ),
        ],
    ));

    // Saturate both origin and fallback single-slot nodes.
    let h1 = eng
        .acquire(base_req(
            "hold-origin",
            "p_origin",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-hold-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(h1.selected_node.node_key, "claude_vm:n1");

    let h2 = eng
        .acquire(base_req(
            "hold-fb",
            "p_fb",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-hold-2",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(h2.selected_node.node_key, "claude_vm:n2");

    // Joint wait enters both `p_origin` (idx 0) and `p_fb` (idx 1).
    let mut wait_req = base_req(
        "joint-waiter",
        "p_origin",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-wait",
        None,
    );
    wait_req
        .api_key_scope
        .allowed_pool_ids
        .push(CompactString::const_new("p_fb"));
    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move { eng.acquire(wait_req).await }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(!waiter.is_finished());

    // On current_thread runtime, releasing fallback sends a slot on branch 1 and sets
    // `claimed = true`; immediately releasing origin causes `pop_next_matching` to prune
    // the claimed ticket and close branch 0 BEFORE the waiter task polls `select!`.
    release_ok(&eng, &h2.lease_id);
    release_ok(&eng, &h1.lease_id);

    let acq = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("joint waiter must not stall")
        .unwrap()
        .expect("branch 0 closing must not drop branch 1's delivered slot");
    assert_eq!(acq.selected_node.node_key, "claude_vm:n2");
    release_ok(&eng, &acq.lease_id);
}

pub(crate) async fn joint_queue_expired_explicit_deadline_rejects_cooldown_wakeup_handoff_and_releases_reservation()
 {
    let clock = Arc::new(scheduler_core::ManualClock::new(100_000));
    let eng = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep_q_exp_dl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_q_exp_dl"),
                queue_max: 8,
                queue_wait_ms: 5_000,
                recovery_wait_ms: 5_000,
                members: vec![member_cfg(
                    "api_endpoint:ep1",
                    NodeType::ApiEndpoint,
                    "ep1",
                    1,
                )],
                ..Default::default()
            }],
            nodes: vec![node_cfg(
                "api_endpoint:ep1",
                NodeType::ApiEndpoint,
                "ep1",
                Provider::Anthropic,
                10,
                2,
                4,
            )],
            ..Default::default()
        },
        ..Default::default()
    });

    let seed = eng
        .acquire(base_req(
            "seed",
            "pool_q_exp_dl",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-seed",
            None,
        ))
        .await
        .unwrap();
    eng.release(ReleaseRequest {
        lease_id: seed.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(429),
        error_class: Some(ErrorClass::RateLimit429),
        error_signature: Some("rate_limit_error".to_owned()),
        retry_after_sec: Some(1),
        ..Default::default()
    });

    let clock_adv = Arc::clone(&clock);
    let waiter = tokio::spawn({
        let eng = Arc::clone(&eng);
        async move {
            eng.acquire_with_deadline(
                base_req(
                    "req_expired_dl",
                    "pool_q_exp_dl",
                    "claude-sonnet-4",
                    ModelFamily::Claude,
                    "s-wait",
                    None,
                ),
                Some(tokio::time::Instant::now() + Duration::from_millis(60)),
            )
            .await
        }
    });

    // Wait until the waiter is queued, then advance ManualClock past the 1s cooldown
    // WITHOUT triggering cooldown_wakeups.notify. When the explicit 60ms deadline expires,
    // wait_joint_pool_queues must reject any wakeup handoff and leave zero active leases.
    for _ in 0..40 {
        if eng.pool_queue_depth("pool_q_exp_dl") > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(eng.pool_queue_depth("pool_q_exp_dl"), 1);
    clock_adv.advance_ms(2_000);

    let err = waiter.await.unwrap().unwrap_err();
    assert!(
        matches!(err, ScheduleError::PoolExhausted { .. }),
        "expired explicit deadline must reject cooldown wakeup handoff, got {err:?}"
    );
    assert_eq!(eng.pool_queue_depth("pool_q_exp_dl"), 0);
    assert_eq!(eng.health().active_leases, 0);

    let follow = eng
        .acquire(base_req(
            "req_after_expired_dl",
            "pool_q_exp_dl",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-after",
            None,
        ))
        .await
        .expect("no slot leak after expired deadline rejection");
    release_ok(&eng, &follow.lease_id);
}

pub(crate) async fn acquire_and_switch_respect_caller_max_wait_ms() {
    let mut pool = escape_pool("p_dl", &[("claude_vm:n1", "n1")]);
    pool.queue_max = 4;
    pool.queue_wait_ms = 5_000;
    pool.slot_switch_enqueue_buffer_ms = 200;

    let eng = boot_escape_engine(
        vec![pool],
        vec![node_cfg(
            "claude_vm:n1",
            NodeType::ClaudeVm,
            "n1",
            Provider::Anthropic,
            8,
            1,
            1,
        )],
    );

    // Hold the single slot so a queued acquire would wait 5s without `max_wait_ms`.
    let hold = eng
        .acquire(base_req(
            "hold-dl",
            "p_dl",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s-hold",
            None,
        ))
        .await
        .unwrap();

    let mut bounded = base_req(
        "bounded-acq",
        "p_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-wait",
        None,
    );
    bounded.max_wait_ms = Some(35);
    let t0 = std::time::Instant::now();
    let err = eng.acquire(bounded).await.unwrap_err();
    assert!(matches!(err, ScheduleError::PoolExhausted { .. }));
    assert!(
        t0.elapsed() < Duration::from_millis(300),
        "queue wait exceeded caller max_wait_ms: {:?}",
        t0.elapsed()
    );

    // A switch whose remaining caller budget is below the 200ms enqueue buffer fails
    // immediately instead of sleeping past the caller deadline.
    let mut next = base_req(
        "bounded-sw",
        "p_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-hold",
        None,
    );
    next.attempt_no = 2;
    next.max_wait_ms = Some(20);
    let t1 = std::time::Instant::now();
    let sw_err = eng
        .switch(SwitchRequest {
            release_lease_id: hold.lease_id.clone(),
            failure: FailureReport {
                http_status: 502,
                error_class: ErrorClass::Server5xx,
                ..Default::default()
            },
            next_attempt: next,
        })
        .await
        .unwrap_err();
    assert!(matches!(sw_err, ScheduleError::PoolExhausted { .. }));
    assert!(
        t1.elapsed() < Duration::from_millis(120),
        "switch enqueue buffer slept past caller max_wait_ms: {:?}",
        t1.elapsed()
    );
}

pub(crate) async fn session_gate_zero_max_wait_fails_fast_without_default_60s_fallback() {
    let mut pool = escape_pool("p_gate_zero", &[("claude_vm:n1", "n1")]);
    pool.session_queue_timeout_ms = 5_000;
    let eng = boot_escape_engine(
        vec![pool],
        vec![node_cfg(
            "claude_vm:n1",
            NodeType::ClaudeVm,
            "n1",
            Provider::Anthropic,
            8,
            4,
            4,
        )],
    );

    // Hold SessionGate for session `s_zero`.
    let hold = eng
        .acquire(base_req(
            "hold-gate-zero",
            "p_gate_zero",
            "claude-sonnet-4",
            ModelFamily::Claude,
            "s_zero",
            None,
        ))
        .await
        .unwrap();

    // Same-session request with `max_wait_ms: Some(0)` MUST fail fast rather than treating `0` as 60s.
    let mut zero_req = base_req(
        "zero-gate-req",
        "p_gate_zero",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s_zero",
        None,
    );
    zero_req.max_wait_ms = Some(0);
    let t0 = std::time::Instant::now();
    let err = eng.acquire(zero_req).await.unwrap_err();
    assert!(
        matches!(err, ScheduleError::SessionQueueTimeout),
        "expected SessionQueueTimeout, got {err:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "SessionGate with 0ms max_wait fell back to long wait: {:?}",
        t0.elapsed()
    );

    release_ok(&eng, &hold.lease_id);
}

pub(crate) async fn ensure_fresh_snapshot_respects_request_max_wait_ms() {
    let pool = escape_pool("p_cfg_dl", &[("claude_vm:n1", "n1")]);
    let eng = boot_escape_engine(
        vec![pool],
        vec![node_cfg(
            "claude_vm:n1",
            NodeType::ClaudeVm,
            "n1",
            Provider::Anthropic,
            8,
            4,
            4,
        )],
    );

    let mut req = base_req(
        "cfg-barrier-dl",
        "p_cfg_dl",
        "claude-sonnet-4",
        ModelFamily::Claude,
        "s-cfg-dl",
        None,
    );
    req.min_config_version = 99;
    req.max_wait_ms = Some(30);
    let t0 = std::time::Instant::now();
    let err = eng.acquire(req).await.unwrap_err();
    assert!(
        matches!(
            err,
            ScheduleError::ConfigVersionTimeout {
                requested: 99,
                current: 1
            }
        ),
        "expected ConfigVersionTimeout, got {err:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "config barrier slept past caller max_wait_ms: {:?}",
        t0.elapsed()
    );
}

pub(crate) async fn mixed_pool_full_queue_wake_never_dispatches_across_native_model_families() {
    let codex_member = member_cfg("codex_vm:gpt1", NodeType::CodexVm, "gpt1", 0);
    let gemini_member = member_cfg("gemini_env:gem1", NodeType::GeminiEnv, "gem1", 1);
    let codex_node = node_cfg(
        "codex_vm:gpt1",
        NodeType::CodexVm,
        "gpt1",
        Provider::Openai,
        8,
        1,
        1,
    );
    let gemini_node = node_cfg(
        "gemini_env:gem1",
        NodeType::GeminiEnv,
        "gem1",
        Provider::Google,
        8,
        1,
        1,
    );
    let pool = PoolConfig {
        id: PoolId::from("pool_mixed_handoff"),
        slug: CompactString::const_new("mixed-handoff"),
        name: CompactString::const_new("Mixed Handoff"),
        provider_scope: ProviderScope::Mixed,
        queue_wait_ms: 1_500,
        queue_max: 16,
        members: vec![codex_member.clone(), gemini_member.clone()],
        ..Default::default()
    };

    let req_gem_probe = base_req(
        "req_static_gem",
        "pool_mixed_handoff",
        "gemini-2.5-pro",
        ModelFamily::Gemini,
        "s_gem_static",
        None,
    );
    let req_gpt_probe = base_req(
        "req_static_gpt",
        "pool_mixed_handoff",
        "gpt-5.4",
        ModelFamily::Openai,
        "s_gpt_static",
        None,
    );
    assert!(!scheduler_core::admission::request_matches_static_node(
        &pool,
        &codex_member,
        &codex_node,
        &req_gem_probe,
    ));
    assert!(!scheduler_core::admission::request_matches_static_node(
        &pool,
        &gemini_member,
        &gemini_node,
        &req_gpt_probe,
    ));
    assert!(scheduler_core::admission::request_matches_static_node(
        &pool,
        &gemini_member,
        &gemini_node,
        &req_gem_probe,
    ));
    assert!(scheduler_core::admission::request_matches_static_node(
        &pool,
        &codex_member,
        &codex_node,
        &req_gpt_probe,
    ));

    let eng = Arc::new(boot_escape_engine(
        vec![pool],
        vec![codex_node, gemini_node],
    ));

    // Fill both 1-concurrency native slots in the mixed pool.
    let gpt_hold = eng
        .acquire(base_req(
            "gpt-hold",
            "pool_mixed_handoff",
            "gpt-5.4",
            ModelFamily::Openai,
            "s-gpt-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(gpt_hold.selected_node.node_key, "codex_vm:gpt1");

    let gem_hold = eng
        .acquire(base_req(
            "gem-hold",
            "pool_mixed_handoff",
            "gemini-2.5-pro",
            ModelFamily::Gemini,
            "s-gem-1",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(gem_hold.selected_node.node_key, "gemini_env:gem1");

    // Enqueue a second Gemini request while `gemini_env:gem1` is saturated.
    let eng_waiter = Arc::clone(&eng);
    let waiter = tokio::spawn(async move {
        eng_waiter
            .acquire(base_req(
                "gem-queued",
                "pool_mixed_handoff",
                "gemini-2.5-pro",
                ModelFamily::Gemini,
                "s-gem-2",
                None,
            ))
            .await
    });

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !waiter.is_finished(),
        "Gemini request must wait in pool queue"
    );

    // Releasing the Codex slot MUST NOT wake the queued Gemini request onto `codex_vm:gpt1`.
    release_ok_with_ttft(&eng, &gpt_hold.lease_id, 20);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !waiter.is_finished(),
        "releasing CodexVm in mixed pool must not hand off to queued Gemini request"
    );

    // Releasing the Gemini slot now wakes the queued Gemini request onto `gemini_env:gem1`.
    release_ok_with_ttft(&eng, &gem_hold.lease_id, 20);
    let woken = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("queued Gemini request must wake after Gemini slot releases")
        .unwrap()
        .unwrap();
    assert_eq!(woken.selected_node.node_key, "gemini_env:gem1");
    assert_eq!(
        woken.explain.affinity.why,
        Some(AffinityWhy::PoolFullQueueWake)
    );
    release_ok_with_ttft(&eng, &woken.lease_id, 20);
}
