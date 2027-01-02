use super::*;

#[test]
fn revalidation_clears_quota_cooldown_on_fresh_spendable_credits_even_at_100_pct() {
    let now = 1_700_000_000_000i64;
    let penalty_since = now - 120_000;
    let exhausted_snap = json!({
        "primary_used_percent": 100.0,
        "secondary_used_percent": 100.0,
    });

    let fresh_credits_sample = QuotaSample {
        snapshot: Some(exhausted_snap.clone()),
        quota: None,
        updated_at_ms: Some(now - 5_000),
        credits: Some(json!({
            "has_credits": true,
            "unlimited": false,
            "balance": "8.25",
            "fetched_at": now - 30_000
        })),
    };
    let eval_fresh =
        evaluate_quota_cooldown_sample_at(&fresh_credits_sample, Some(penalty_since), now);
    assert!(eval_fresh.clear);
    assert_eq!(eval_fresh.reason, "credits_spendable");

    let unlimited_sample = QuotaSample {
        snapshot: Some(exhausted_snap.clone()),
        quota: None,
        updated_at_ms: Some(now - 5_000),
        credits: Some(json!({
            "has_credits": false,
            "unlimited": true,
            "fetched_at": now - 10_000
        })),
    };
    let eval_unlim = evaluate_quota_cooldown_sample_at(&unlimited_sample, Some(penalty_since), now);
    assert!(eval_unlim.clear);
    assert_eq!(eval_unlim.reason, "credits_spendable");

    let expired_credits_sample = QuotaSample {
        snapshot: Some(exhausted_snap.clone()),
        quota: None,
        updated_at_ms: Some(now - 5_000),
        credits: Some(json!({
            "has_credits": true,
            "unlimited": false,
            "fetched_at": now - 11 * 60 * 1000
        })),
    };
    let eval_expired =
        evaluate_quota_cooldown_sample_at(&expired_credits_sample, Some(penalty_since), now);
    assert!(!eval_expired.clear);
    assert_eq!(eval_expired.reason, "window_full");

    let stale_sample = QuotaSample {
        snapshot: Some(exhausted_snap),
        quota: None,
        updated_at_ms: Some(penalty_since - 1_000),
        credits: Some(json!({
            "has_credits": true,
            "unlimited": true,
            "fetched_at": now - 1_000
        })),
    };
    let eval_stale = evaluate_quota_cooldown_sample_at(&stale_sample, Some(penalty_since), now);
    assert!(!eval_stale.clear);
    assert_eq!(eval_stale.reason, "sample_stale");
}

fn weekly_reading(engine: &SchedulerEngine, spendable: bool) -> Value {
    let now = engine.now_ms();
    let (_, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
        &json!({"primary_window": {
            "used_percent": 100, "limit_window_seconds": 604800, "reset_after_seconds": 86400
        }}),
        now as i64,
    );
    let credits = json!({
        "has_credits": spendable, "unlimited": false, "fetched_at": iso(now)
    });
    assert!(push_persisted_quota_reading(
        engine,
        "vm-test",
        &usage,
        Some(&credits),
        now as i64
    ));
    json!({"ok": true, "usage": usage, "credits": credits})
}

fn credit_request(id: &str) -> scheduler_proto::AcquireRequest {
    scheduler_proto::AcquireRequest {
        request_id: id.into(),
        origin_pool_id: "__virtual_codex__".into(),
        api_key_scope: scheduler_proto::ApiKeyScope {
            default_pool_id: Some("__virtual_codex__".into()),
            ..Default::default()
        },
        model: "gpt-5.4".into(),
        model_family: scheduler_proto::ModelFamily::Openai,
        protocol: "openai_responses".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn stale_weekly_credits_share_one_read_and_reselect() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let engine = Arc::new(engine);
    weekly_reading(&engine, true);
    clock.advance_ms(scheduler_proto::CODEX_CREDITS_TTL_MS);
    assert!(!gate_reached(&engine));
    clock.advance_ms(1);
    let mut stale = Vec::new();
    let live = engine.live_snapshot_with_credit_checks(Some(&mut stale));
    assert_eq!(live.nodes[0].node_cooldown_until_ms, 0);
    assert_eq!(stale.len(), 1);
    let monitor = Arc::new(CodexCooldownRevalidator::new(None));
    let calls = Arc::new(AtomicI64::new(0));
    let count = calls.clone();
    let weak = Arc::downgrade(&engine);
    engine.codex_credit_recheck.get_or_init(|| {
        Box::new(move |id, grant| {
            let engine = weak.upgrade()?;
            assert!(engine.codex_credit_check_pending(NODE_KEY, &grant));
            let count = count.clone();
            monitor.check_credits(id, grant, async move {
                count.fetch_add(1, Ordering::Relaxed);
                weekly_reading(&engine, true)
            })
        })
    });
    assert!(!engine.explain(credit_request("dry")).await.unwrap().ok);
    let (id, grant) = stale.pop().unwrap();
    let mut scheduled = engine.codex_credit_recheck.get().unwrap()(&id, grant).unwrap();
    let (a, b) = tokio::join!(
        engine.acquire(credit_request("a")),
        engine.acquire(credit_request("b"))
    );
    scheduled.changed().await.unwrap();
    assert!(*scheduled.borrow());
    assert_eq!(a.unwrap().selected_node.node_key, NODE_KEY);
    assert_eq!(b.unwrap().selected_node.node_key, NODE_KEY);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(!gate_reached(&engine));
}

#[tokio::test(start_paused = true)]
async fn stale_credit_failure_backs_off_and_independent_cooldowns_stay_closed() {
    let (engine, clock) = boot_codex_engine_with_clock();
    weekly_reading(&engine, true);
    clock.advance_ms(scheduler_proto::CODEX_CREDITS_TTL_MS + 1);
    let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
    let monitor = Arc::new(CodexCooldownRevalidator::new(None));
    let failed = || monitor.check_credits("vm-test", grant.clone(), async { json!({"ok":false}) });
    let mut result = failed().unwrap();
    result.changed().await.unwrap();
    assert!(!*result.borrow());
    assert!(failed().is_none());
    assert!(gate_reached(&engine));
    for reason in ["rate_limit_429", "quota_exhausted", "auth_error"] {
        let until = engine.now_ms() + 60_000;
        let penalty = scheduler_proto::NodePenaltyDto {
            codex_grant: grant.clone(),
            node_key: NODE_KEY.into(),
            node_type: NodeType::CodexVm,
            node_id: "vm-test".into(),
            model_scope: "*".into(),
            reason: reason.into(),
            cooldown_until_ms: until,
            ladder_step: 1,
            permanent: false,
            updated_at_ms: engine.now_ms(),
        };
        engine.hydrate_persisted_state(&[], &[penalty], &[]);
        let mut stale = Vec::new();
        let live = engine.live_snapshot_with_credit_checks(Some(&mut stale));
        assert!(stale.is_empty());
        assert_eq!(live.nodes[0].node_cooldown_until_ms, until);
        clock.advance_ms(60_001);
    }
    tokio::time::advance(Duration::from_secs(1801)).await;
    let empty = weekly_reading(&engine, false);
    let mut result = monitor
        .check_credits("vm-test", grant.clone(), async move { empty })
        .unwrap();
    result.changed().await.unwrap();
    assert!(!*result.borrow());
    assert!(failed().is_none());
    let mut stale = Vec::new();
    engine.live_snapshot_with_credit_checks(Some(&mut stale));
    assert!(stale.is_empty() && gate_reached(&engine));
}

fn stale_credit_pool_with_peer() -> (SchedulerEngine, Arc<scheduler_core::ManualClock>) {
    let (engine, clock) = boot_codex_engine_with_clock();
    let mut boot = codex_bootstrap_request();
    let mut peer = boot.config_snapshot.nodes[0].clone();
    peer.node_id = "peer".into();
    peer.node_key = "codex_vm:peer".into();
    peer.account_session_key = Some(peer.node_key.clone());
    let pool = &mut boot.config_snapshot.pools[0];
    let mut member = pool.members[0].clone();
    member.node_key = peer.node_key.clone();
    member.node_id = peer.node_id.clone();
    pool.members.push(member);
    boot.config_snapshot.nodes.push(peer);
    boot.config_snapshot.config_version = 2;
    boot.config_version = Some(2);
    engine.bootstrap(boot);
    weekly_reading(&engine, true);
    clock.advance_ms(scheduler_proto::CODEX_CREDITS_TTL_MS + 1);
    (engine, clock)
}

#[tokio::test(start_paused = true)]
async fn stale_credit_check_never_delays_a_peer_and_obeys_the_request_deadline() {
    let (engine, _) = stale_credit_pool_with_peer();
    let monitor = Arc::new(CodexCooldownRevalidator::new(None));
    let checks = monitor.clone();
    engine.codex_credit_recheck.get_or_init(|| {
        Box::new(move |id, grant| checks.check_credits(id, grant, std::future::pending()))
    });
    let start = Instant::now();
    let lease = engine.acquire(credit_request("peer")).await.unwrap();
    assert_eq!(lease.selected_node.node_id, "peer");
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert!(monitor.credits.lock().contains_key("vm-test"));
    let mut req = credit_request("alone");
    req.exclude_nodes.push("codex_vm:peer".into());
    req.max_wait_ms = Some(50);
    assert!(engine.acquire(req).await.is_err());
    assert_eq!(start.elapsed(), Duration::from_millis(50));
}

async fn assert_credit_check_recovery(timeout: bool) {
    use scheduler_proto::QueueKind;

    let (engine, clock) = stale_credit_pool_with_peer();
    let key = "codex_vm:peer";
    let penalty = scheduler_proto::NodePenaltyDto {
        codex_grant: engine.config_snapshot().codex_grant(key).unwrap(),
        node_key: key.into(),
        node_type: NodeType::CodexVm,
        node_id: "peer".into(),
        model_scope: "*".into(),
        reason: "rate_limit_429".into(),
        cooldown_until_ms: engine.now_ms() + 5_000,
        ladder_step: 1,
        permanent: false,
        updated_at_ms: engine.now_ms(),
    };
    engine.hydrate_persisted_state(&[], std::slice::from_ref(&penalty), &[]);
    let (tx, rx) = watch::channel(false);
    let calls = Arc::new(AtomicI64::new(0));
    let count = calls.clone();
    engine.codex_credit_recheck.get_or_init(|| {
        Box::new(move |id, _| {
            assert_eq!(id, "vm-test");
            count.fetch_add(1, Ordering::Relaxed);
            Some(rx.clone())
        })
    });
    if !timeout {
        let mut fast = credit_request("no-queue");
        fast.no_queue = true;
        fast.exclude_nodes.push(key.into());
        let start = Instant::now();
        assert!(engine.acquire(fast).await.is_err());
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
        tx.send(false).unwrap();
    }

    let mut req = credit_request("recover");
    req.max_wait_ms = Some(8_000);
    let acquire = engine.acquire(req);
    tokio::pin!(acquire);
    if timeout {
        let before = tokio::time::timeout(Duration::from_millis(2_900), &mut acquire).await;
        assert!(before.is_err());
        assert_eq!(engine.live_snapshot().global_queue_depth, 0);
        clock.advance_ms(3_000);
    }
    let queued = tokio::time::timeout(Duration::from_millis(200), &mut acquire).await;
    assert!(queued.is_err());
    assert_eq!(engine.live_snapshot().global_queue_depth, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    clock.set(penalty.cooldown_until_ms + 1);
    engine.process_due_cooldown_wakeups();
    let lease = acquire.await.unwrap();
    assert_eq!(lease.selected_node.node_key, key);
    assert_eq!(lease.explain.queue_kind, Some(QueueKind::Recovery));
}

#[tokio::test(start_paused = true)]
async fn negative_credit_check_preserves_peer_recovery_and_no_queue() {
    assert_credit_check_recovery(false).await;
}

#[tokio::test(start_paused = true)]
async fn timed_out_credit_check_preserves_peer_recovery() {
    assert_credit_check_recovery(true).await;
}

#[test]
fn control_plane_false_first_then_late_official_true_keeps_the_gate_shut() {
    let probed_at = CLOCK_T0 - 60_000;
    let (usage, credits) = refreshed_usage(probed_at, 100.0, 100.0);
    let vm = json!({
        "id": "vm-test", "platform": "openai", "status": "running",
        "codex": {
            "chatgpt_account_id": "acct-fixture-2",
            "extra": { "codex_quota_account": vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account("acct-fixture-2")) },
            "credits": { "has_credits": false, "unlimited": false,
                         "fetched_at": iso(CLOCK_T0 - 30_000) },
        },
    });
    let (engine, clock) = boot_codex_engine_from_records(&vm, None);
    push_traffic_headers(&engine, &codex_rate_limit_headers("100", "100"));
    clock.advance_ms(1_000);
    control_plane_tick(&engine, &vm, None);
    assert_eq!(live_spendable(&engine), Some(false));
    clock.advance_ms(1_000);

    push_persisted_quota_reading(&engine, "vm-test", &usage, Some(&credits), probed_at as i64);

    assert_eq!(live_spendable(&engine), Some(false));
    assert!(gate_reached(&engine));
    clock.advance_ms(1_000);
    control_plane_tick(&engine, &vm, None);
    assert_eq!(live_spendable(&engine), Some(false));
    assert!(gate_reached(&engine));
}

#[test]
fn weekly_only_refresh_reopens_the_gate_and_allows_cooldown_recovery() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let before = engine.now_ms();
    push_passive_reading(&engine, 0.0, 100.0, None, Some(before + 41 * 3_600_000));
    assert!(
        live_node(&engine)
            .restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
    );
    clock.advance_ms(1_000);
    let now = engine.now_ms() as i64;
    let (_, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
        &json!({"primary_window": {
            "used_percent": 0, "limit_window_seconds": 604800, "reset_after_seconds": 604800
        }}),
        now,
    );
    let sample = extract_quota_sample(&json!({"ok": true, "usage": usage})).unwrap();
    assert!(push_persisted_quota_reading(
        &engine, "vm-test", &usage, None, now
    ));
    let node = live_node(&engine);
    assert_eq!(node.quota_util_7d_pct, 0.0);
    assert_eq!(node.quota_reset_7d_at_ms, Some(now as u64 + 604_800_000));
    assert!(!node.restricted);
    let decision = evaluate_quota_cooldown_sample_at(&sample, Some(before as i64), now);
    assert!(decision.clear, "{}", decision.reason);
}

#[test]
fn weekly_revalidation_keeps_incomplete_stale_and_limited_samples_closed() {
    let now = 1_700_000_000_000;
    let check = |patch: Value, status: &str, at| {
        let mut snapshot = json!({"primary_window_minutes": 10080, "primary_used_percent": 0});
        snapshot
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let sample = QuotaSample {
            snapshot: Some(snapshot),
            quota: Some(json!({"status_7d": status})),
            credits: None,
            updated_at_ms: Some(at),
        };
        let decision = evaluate_quota_cooldown_sample_at(&sample, Some(now - 1), now);
        assert!(!decision.clear);
        decision.reason
    };
    for partial in [
        json!({"primary_window_minutes": 300}),
        json!({"primary_window_minutes": null}),
        json!({"primary_used_percent": null}),
        json!({"secondary_window_minutes": 300}),
        json!({"secondary_reset_after_seconds": 600}),
        json!({"secondary_used_percent": "unknown"}),
    ] {
        assert_eq!(check(partial, "ok", now), "window_missing");
    }
    assert_eq!(check(json!({}), "ok", now - 1), "sample_stale");
    assert_eq!(check(json!({}), "limited", now), "window_limited");
    assert_eq!(
        check(json!({"primary_used_percent": 100}), "ok", now),
        "window_full"
    );
}

#[test]
fn spendable_credits_sample_reopens_gate_while_windows_stay_full() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let reset_at_ms = clock.current_ms() + 3_600_000;
    push_passive_reading(&engine, 100.0, 100.0, Some(reset_at_ms), Some(reset_at_ms));
    clock.advance_ms(1_000);
    let now = engine.now_ms();

    let sample = QuotaSample {
        snapshot: Some(json!({
            "primary_used_percent": 100.0,
            "primary_window_minutes": 300,
            "primary_reset_at": iso(reset_at_ms),
            "secondary_used_percent": 100.0,
            "secondary_window_minutes": 10080,
            "secondary_reset_at": iso(reset_at_ms),
        })),
        quota: None,
        credits: Some(json!({
            "has_credits": true,
            "unlimited": false,
            "balance": "8.25",
            "fetched_at": iso(now),
        })),
        updated_at_ms: Some(now as i64),
    };
    let decision =
        evaluate_quota_cooldown_sample_at(&sample, Some(now as i64 - 60_000), now as i64);
    assert!(decision.clear);
    assert_eq!(decision.reason, "credits_spendable");
    assert!(push_fresh_quota_sample(
        &engine,
        NodeKey::from(NODE_KEY),
        &sample
    ));

    let live = engine.live_snapshot();
    let node = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == NODE_KEY)
        .expect("node present");
    assert!(
        (node.quota_util_5h_pct - 100.0).abs() < 0.01,
        "the reading stays what the probe reported"
    );
    assert!(
        !node.restricted,
        "spendable credits must waive the quota gate"
    );
}
