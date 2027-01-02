use super::*;

#[test]
fn reimport_probes_only_a_known_spent_week_and_accepts_a_fresh_grant_reading() {
    let (engine, clock) = boot_codex_engine_from_records(&codex_vm_with_account("a"), None);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    engine
        .codex_reimport_refresh
        .get_or_init(|| Box::new(move |id, grant| tx.try_send((id, grant)).unwrap()));
    let replace = |account: &str, member: u8| {
        let mut snap = engine.config_snapshot().raw.clone();
        let version = snap.config_version + 1;
        snap.nodes[0].account_session_key = Some(account.into());
        snap.codex_grant_versions.insert(NODE_KEY.into(), version);
        snap.codex_member_hashes
            .insert(NODE_KEY.into(), [member; 32]);
        engine.sync_config(scheduler_proto::ConfigSyncRequest {
            config_version: version,
            config_snapshot: snap,
        });
        engine.config_snapshot().codex_grant(NODE_KEY).unwrap()
    };
    let reset = CLOCK_T0 + 60_000;
    let owner = engine
        .config_snapshot()
        .codex_grant(NODE_KEY)
        .unwrap()
        .account_key;
    let old = replace(&owner, 1);
    assert!(rx.try_recv().is_err());
    push_passive_reading(&engine, 82.0, 100.0, Some(reset), Some(reset));
    clock.advance_ms(1_000);
    let new = replace(&owner, 1);
    assert_eq!(rx.try_recv().unwrap(), ("vm-test".into(), new.clone()));
    assert_eq!(live_node(&engine).quota_util_5h_pct, 0.0);
    assert!(
        engine
            .node_quota_samples(NODE_KEY, &owner)
            .iter()
            .all(Option::is_none)
    );

    let probe = |grant, at| {
        let (usage, _) = refreshed_usage(at, 12.0, 21.0);
        push_grant_quota_reading(
            &engine,
            "vm-test",
            &usage,
            None,
            at as i64,
            grant,
            &Default::default(),
        )
    };
    assert!(!probe(&old, engine.now_ms()));
    push_passive_reading(&engine, 12.0, 100.0, None, None);
    probe(&new, CLOCK_T0 + 500);
    assert_eq!(live_node(&engine).quota_util_7d_pct, 100.0);
    assert_eq!(live_node(&engine).quota_reset_7d_at_ms, Some(reset));
    clock.advance_ms(1_000);
    assert!(probe(&new, engine.now_ms()));
    assert_eq!(live_node(&engine).quota_util_7d_pct, 21.0);
    assert!(!live_node(&engine).restricted);

    for (account, member, pct, until) in [
        (owner.as_str(), 1, 99.0, Some(reset)),
        (owner.as_str(), 1, 100.0, Some(CLOCK_T0)),
        (owner.as_str(), 1, 100.0, None),
        (owner.as_str(), 2, 100.0, Some(reset)),
        ("openai:b", 2, 100.0, Some(reset)),
        (NODE_KEY, 2, 100.0, Some(reset)),
        (NODE_KEY, 2, 100.0, Some(reset)),
    ] {
        push_passive_reading(&engine, 100.0, pct, Some(reset), until);
        replace(account, member);
        assert_eq!(live_node(&engine).quota_util_7d_pct, 0.0);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn refreshed_openai_quota_reaches_the_owned_scheduler_node() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let (usage, credits) = refreshed_usage(now, 44.0, 21.0);

    assert!(push_persisted_quota_reading(
        &engine,
        "vm-test",
        &usage,
        Some(&credits),
        now as i64
    ));

    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 44.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
    assert!(
        (node.quota_util_7d_pct - 21.0).abs() < 0.01,
        "7d: {}",
        node.quota_util_7d_pct
    );
    let reset_7d = node.quota_reset_7d_at_ms.expect("7d reset installed");
    assert!(
        reset_7d.abs_diff(now + 86_400_000) < 2_000,
        "7d reset: {reset_7d}"
    );
    assert!(
        engine
            .node_quota_samples(NODE_KEY, NODE_KEY)
            .iter()
            .all(Option::is_none),
        "a probe reading is not a traffic observation"
    );
}

#[test]
fn a_refresh_sampled_before_a_newer_traffic_frame_keeps_the_traffic_reading() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let sampled_at = now - 5_000;
    push_passive_reading(&engine, 100.0, 40.0, Some(now + 3_600_000), None);
    let (usage, _) = refreshed_usage(sampled_at, 30.0, 12.0);

    push_persisted_quota_reading(&engine, "vm-test", &usage, None, sampled_at as i64);

    let node = live_node(&engine);
    assert_eq!(
        node.quota_util_5h_pct, 100.0,
        "older probe must not reopen the gate"
    );
    assert_eq!(node.quota_util_7d_pct, 40.0);
    assert!(
        node.restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
    );
}

#[test]
fn older_probe_keeps_newer_traffic_when_only_vm_json_has_the_account() {
    let sampled_at = CLOCK_T0;
    let row = passive_runtime_row(CLOCK_T0 - 60_000, "20", "8");
    let (engine, clock) =
        boot_codex_engine_from_records(&codex_vm_with_account("acct-fixture-1"), Some(&row));
    clock.advance_ms(2_000);
    push_traffic_headers(&engine, &codex_rate_limit_headers("100", "40"));
    assert!(gate_reached(&engine));
    clock.advance_ms(3_000);
    let (usage, _) = refreshed_usage(sampled_at, 30.0, 12.0);

    push_persisted_quota_reading(&engine, "vm-test", &usage, None, sampled_at as i64);

    let node = live_node(&engine);
    assert_eq!(
        node.quota_util_5h_pct, 100.0,
        "older probe must not reopen the gate"
    );
    assert!(gate_reached(&engine));
    let snapshot = engine.config_snapshot();
    let key = snapshot
        .get_node(NODE_KEY)
        .and_then(|n| n.account_session_key.as_deref());
    assert_eq!(
        key,
        Some(
            vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account(
                "acct-fixture-1"
            ))
            .as_str()
        )
    );
    assert!(key.is_some_and(|k| k.starts_with("openai:")));
}

#[test]
fn older_probe_keeps_newer_traffic_on_a_slot_without_any_account() {
    let sampled_at = CLOCK_T0;
    let vm = json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} });
    let (engine, clock) = boot_codex_engine_from_records(&vm, None);
    clock.advance_ms(2_000);
    push_traffic_headers(&engine, &codex_rate_limit_headers("100", "40"));
    clock.advance_ms(3_000);
    let (usage, _) = refreshed_usage(sampled_at, 30.0, 12.0);

    push_persisted_quota_reading(&engine, "vm-test", &usage, None, sampled_at as i64);

    assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
    assert!(gate_reached(&engine));
}

#[test]
fn older_probe_credits_do_not_reopen_the_gate_newer_traffic_closed() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let sampled_at = clock.current_ms();
    clock.advance_ms(2_000);
    let mut headers = codex_rate_limit_headers("100", "40");
    headers.insert(
        "x-codex-credits-has-credits",
        http::HeaderValue::from_static("false"),
    );
    headers.insert(
        "x-codex-credits-unlimited",
        http::HeaderValue::from_static("false"),
    );
    push_traffic_headers(&engine, &headers);
    assert!(gate_reached(&engine));
    clock.advance_ms(3_000);
    let (usage, credits) = refreshed_usage(sampled_at, 30.0, 12.0);
    assert_eq!(credits["has_credits"], json!(true));

    push_persisted_quota_reading(
        &engine,
        "vm-test",
        &usage,
        Some(&credits),
        sampled_at as i64,
    );

    let node = live_node(&engine);
    assert_eq!(node.quota_util_5h_pct, 100.0);
    assert!(
        gate_reached(&engine),
        "stale probe credits must not waive the gate: {:?}",
        node.restrict_reasons
    );
}

#[test]
fn probes_returning_out_of_order_keep_the_newer_sample() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let first = clock.current_ms();
    let second = first + 1_000;
    clock.advance_ms(3_000);
    let (newer, _) = refreshed_usage(second, 100.0, 40.0);
    push_persisted_quota_reading(&engine, "vm-test", &newer, None, second as i64);
    assert!(gate_reached(&engine));
    clock.advance_ms(2_000);
    let (older, _) = refreshed_usage(first, 30.0, 12.0);

    push_persisted_quota_reading(&engine, "vm-test", &older, None, first as i64);

    assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
    assert!(gate_reached(&engine));
}

#[test]
fn a_late_seed_of_an_older_record_keeps_the_newer_seeded_reading() {
    let (engine, _clock) = boot_codex_engine_with_clock();
    let now = engine.now_ms();
    let newer = persisted_codex_vm("vm-test", now - 60_000, 100.0, 40.0);
    let older = persisted_codex_vm("vm-test", now - 600_000, 30.0, 12.0);
    assert_eq!(
        seed_scheduler_from_codex_slots(&engine, [(newer, None)], now as i64),
        1
    );

    seed_scheduler_from_codex_slots(&engine, [(older, None)], now as i64);

    assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
}

#[test]
fn refreshed_openai_quota_replaces_an_exhausted_reading() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let now = engine.now_ms();
    push_passive_reading(&engine, 100.0, 40.0, Some(now + 3_600_000), None);
    clock.advance_ms(1_000);
    let now = engine.now_ms();
    assert!(
        live_node(&engine)
            .restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
    );
    let (usage, credits) = refreshed_usage(now, 30.0, 40.0);

    assert!(push_persisted_quota_reading(
        &engine,
        "vm-test",
        &usage,
        Some(&credits),
        now as i64
    ));

    let node = live_node(&engine);
    assert!((node.quota_util_5h_pct - 30.0).abs() < 0.01);
    assert!(
        !node
            .restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
        "quota gate must reopen on the refreshed reading"
    );
}

#[test]
fn refreshed_openai_quota_for_an_unconfigured_slot_is_not_pushed() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let (usage, credits) = refreshed_usage(now, 44.0, 21.0);

    assert!(!push_persisted_quota_reading(
        &engine,
        "vm-ghost",
        &usage,
        Some(&credits),
        now as i64
    ));
    let node = live_node(&engine);
    assert_eq!(node.quota_util_5h_pct, 0.0);
}

#[test]
fn probe_sample_with_a_durationless_secondary_files_it_under_7d() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let sample = QuotaSample {
        snapshot: Some(json!({
            "primary_used_percent": 64.0,
            "primary_window_minutes": 300,
            "primary_reset_at": iso(now + 3_600_000),
            "secondary_used_percent": 18.0,
            "secondary_reset_at": iso(now + 86_400_000),
        })),
        quota: None,
        credits: None,
        updated_at_ms: Some(now as i64),
    };
    let limits = vm2_schedcfg::codex::normalize_codex_limits(sample.snapshot.as_ref().unwrap());
    assert_eq!(limits["used_5h_percent"].as_f64(), Some(64.0));
    assert_eq!(limits["used_7d_percent"].as_f64(), Some(18.0));

    assert!(push_fresh_quota_sample(
        &engine,
        NodeKey::from(NODE_KEY),
        &sample
    ));

    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 64.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
    assert!(
        (node.quota_util_7d_pct - 18.0).abs() < 0.01,
        "7d: {}",
        node.quota_util_7d_pct
    );
}

#[test]
fn probe_sample_with_a_custom_24h_window_leaves_the_5h_reading_alone() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let sample = QuotaSample {
        snapshot: Some(json!({
            "primary_used_percent": 40.0,
            "primary_window_minutes": 300,
            "primary_reset_at": iso(now + 3_600_000),
            "secondary_used_percent": 95.0,
            "secondary_window_minutes": 1440,
            "secondary_reset_at": iso(now + 43_200_000),
        })),
        quota: None,
        credits: None,
        updated_at_ms: Some(now as i64),
    };

    assert!(push_fresh_quota_sample(
        &engine,
        NodeKey::from(NODE_KEY),
        &sample
    ));

    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 40.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
    assert_eq!(
        node.quota_util_7d_pct, 0.0,
        "a 24h window is not the 7d window"
    );
}

#[test]
fn probe_sample_with_only_a_24h_window_is_not_filed_under_7d() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let sample = QuotaSample {
        snapshot: Some(json!({
            "primary_used_percent": 88.0,
            "primary_window_minutes": 1440,
            "primary_reset_at": iso(now + 43_200_000),
        })),
        quota: None,
        credits: None,
        updated_at_ms: Some(now as i64),
    };

    push_fresh_quota_sample(&engine, NodeKey::from(NODE_KEY), &sample);

    let node = live_node(&engine);
    assert_eq!(node.quota_util_5h_pct, 0.0);
    assert_eq!(
        node.quota_util_7d_pct, 0.0,
        "a 24h window is not the 7d window"
    );
}

#[test]
fn an_older_probe_answer_does_not_overwrite_the_newer_vm_record() {
    let root = std::env::temp_dir().join(format!("codex-quota-file-order-{}", std::process::id()));
    std::fs::create_dir_all(root.join("vms")).unwrap();
    let store = vm2_slot::vm_file::VmStore::new(
        root.to_string_lossy().into_owned(),
        std::sync::Arc::new(vm2_slot::util::FixedClock(CLOCK_T0 as i64)),
    );
    std::fs::write(
        root.join("vms").join("vm-test.json"),
        serde_json::to_vec(&json!({ "id": "vm-test", "platform": "openai", "codex": {} })).unwrap(),
    )
    .unwrap();
    let first = CLOCK_T0 - 5_000;
    let second = CLOCK_T0 - 4_000;
    let write = |sampled_at: u64, used_5h: f64| {
        let now_s = (sampled_at / 1000) as i64;
        let (extra, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
            &json!({ "primary_window": {
                "used_percent": used_5h, "limit_window_seconds": 18000,
                "reset_at": now_s + 3600,
            } }),
            sampled_at as i64,
        );
        crate::cp_routes::vm_codex::patch_vm_quota_record_for_test(
            &store,
            &extra,
            &usage,
            sampled_at as i64,
        )
    };

    assert_eq!(write(second, 100.0), Some(true));
    assert_eq!(
        write(first, 30.0),
        Some(false),
        "the older answer is skipped"
    );

    let on_disk: Value =
        serde_json::from_slice(&std::fs::read(root.join("vms").join("vm-test.json")).unwrap())
            .unwrap();
    std::fs::remove_dir_all(&root).ok();
    assert_eq!(
        on_disk["codex"]["extra"]["codex_5h_used_percent"].as_f64(),
        Some(100.0)
    );
}

#[test]
fn refreshed_openai_quota_is_not_pushed_while_codex_is_not_dataplane_owned() {
    let engine = boot_codex_engine();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let now = engine.now_ms();
    let (usage, credits) = refreshed_usage(now, 44.0, 21.0);

    assert!(!push_persisted_quota_reading(
        &engine,
        "vm-test",
        &usage,
        Some(&credits),
        now as i64
    ));
    let node = live_node(&engine);
    assert!(
        node.quota_util_5h_pct.abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
}

#[test]
fn relative_reset_of_a_probe_sample_counts_from_its_sample_time() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let sampled_at = now - 1_800_000;
    let sample = QuotaSample {
        snapshot: Some(json!({
            "primary_used_percent": 47.0,
            "primary_window_minutes": 300,
            "primary_reset_after_seconds": 3600,
            "secondary_used_percent": 12.0,
            "secondary_window_minutes": 10080,
            "secondary_reset_after_seconds": 86400,
        })),
        quota: None,
        credits: None,
        updated_at_ms: Some(sampled_at as i64),
    };

    assert!(push_fresh_quota_sample(
        &engine,
        NodeKey::from(NODE_KEY),
        &sample
    ));

    let node = live_node(&engine);
    assert_eq!(node.quota_reset_7d_at_ms, Some(sampled_at + 86_400_000));
}

#[test]
fn a_future_stamped_probe_does_not_block_a_later_normal_probe() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let skewed = CLOCK_T0 + 86_400_000;
    let (future, _) = refreshed_usage(skewed, 100.0, 40.0);
    push_persisted_quota_reading(&engine, "vm-test", &future, None, skewed as i64);
    assert!(gate_reached(&engine));
    clock.advance_ms(60_000);
    let now = engine.now_ms();
    let (normal, _) = refreshed_usage(now, 30.0, 12.0);

    push_persisted_quota_reading(&engine, "vm-test", &normal, None, now as i64);

    assert_eq!(live_node(&engine).quota_util_5h_pct, 30.0);
    assert!(!gate_reached(&engine));
}

#[test]
fn a_future_stamped_vm_record_does_not_block_a_later_probe_write() {
    let (root, store) = temp_vm_store("p22-future-disk");
    write_vm(
        &root,
        &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
    );
    let skewed = CLOCK_T0 + 86_400_000;
    crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(skewed, Some(100.0), Some(40.0), None),
        skewed as i64,
        CLOCK_T0 as i64,
        None,
    );
    let later = CLOCK_T0 + 60_000;

    crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(later, Some(30.0), Some(12.0), None),
        later as i64,
        later as i64,
        None,
    );

    let on_disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(&root).ok();
    assert_eq!(
        on_disk["codex"]["extra"]["codex_5h_used_percent"].as_f64(),
        Some(30.0)
    );
}

#[test]
fn revalidated_sample_installs_fresh_reading_and_reopens_quota_gate() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let reset_5h_at_ms = clock.current_ms() + 3_600_000;
    let reset_7d_at_ms = clock.current_ms() + 86_400_000;
    push_passive_reading(
        &engine,
        100.0,
        100.0,
        Some(reset_5h_at_ms),
        Some(reset_7d_at_ms),
    );
    clock.advance_ms(1_000);
    let now = engine.now_ms();
    {
        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == NODE_KEY)
            .expect("node present");
        assert!(
            node.restrict_reasons
                .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
            "stale 100% reading must keep the node behind the quota gate"
        );
    }
    let samples_before = format!("{:?}", engine.node_quota_samples(NODE_KEY, NODE_KEY));

    let fresh = QuotaSample {
        snapshot: Some(json!({
            "primary_used_percent": 30.0,
            "primary_window_minutes": 300,
            "primary_reset_at": iso(reset_5h_at_ms),
            "secondary_used_percent": 12.0,
            "secondary_window_minutes": 10080,
            "secondary_reset_at": iso(reset_7d_at_ms),
        })),
        quota: None,
        credits: None,
        updated_at_ms: Some(now as i64),
    };
    let decision = evaluate_quota_cooldown_sample_at(&fresh, Some(now as i64 - 60_000), now as i64);
    assert!(
        decision.clear,
        "fresh sample must clear: {}",
        decision.reason
    );
    assert!(push_fresh_quota_sample(
        &engine,
        NodeKey::from(NODE_KEY),
        &fresh
    ));

    let live = engine.live_snapshot();
    let node = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == NODE_KEY)
        .expect("node present");
    assert!((node.quota_util_5h_pct - 30.0).abs() < 0.01);
    assert!((node.quota_util_7d_pct - 12.0).abs() < 0.01);
    assert_eq!(node.quota_reset_7d_at_ms, Some(reset_7d_at_ms));
    assert!(!node.restricted, "quota gate must reopen");
    assert!(
        !node
            .restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
    );
    assert_eq!(
        format!("{:?}", engine.node_quota_samples(NODE_KEY, NODE_KEY)),
        samples_before,
        "a probe reading must stay out of the passive quota sample cache"
    );
}

#[test]
fn revalidated_sample_leaves_absent_fields_untouched() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let past_5h_reset = clock.current_ms() - 60_000;
    let reset_7d_at_ms = clock.current_ms() + 86_400_000;
    push_passive_reading(
        &engine,
        100.0,
        42.0,
        Some(past_5h_reset),
        Some(reset_7d_at_ms),
    );
    clock.advance_ms(1_000);
    let now = engine.now_ms();

    let partial = QuotaSample {
        snapshot: Some(json!({
            "primary_used_percent": 30.0,
            "primary_window_minutes": 300,
        })),
        quota: None,
        credits: None,
        updated_at_ms: Some(now as i64),
    };
    let update = quota_telemetry_from_sample(NodeKey::from(NODE_KEY), &partial, [false; 2])
        .expect("partial sample still yields an update");
    assert_eq!(update.quota_util_5h_pct, Some(30.0));
    assert_eq!(update.quota_util_7d_pct, None);
    assert_eq!(update.quota_reset_5h_at_ms, None);
    assert_eq!(update.quota_reset_7d_at_ms, None);
    assert_eq!(update.has_spendable_credits, None);
    assert_eq!(update.quota_official_probe, Some(true));

    assert!(push_fresh_quota_sample(
        &engine,
        NodeKey::from(NODE_KEY),
        &partial
    ));
    let live = engine.live_snapshot();
    let node = live
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == NODE_KEY)
        .expect("node present");
    assert_eq!(node.quota_util_5h_pct, 0.0);
    assert!((node.quota_util_7d_pct - 42.0).abs() < 0.01);
    assert_eq!(node.quota_reset_7d_at_ms, Some(reset_7d_at_ms));
}

#[test]
fn push_skips_empty_sample_and_unconfigured_node() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let empty = QuotaSample {
        snapshot: None,
        quota: None,
        credits: None,
        updated_at_ms: None,
    };
    assert!(!push_fresh_quota_sample(
        &engine,
        NodeKey::from(NODE_KEY),
        &empty
    ));

    let sample = QuotaSample {
        snapshot: Some(json!({ "primary_used_percent": 30.0 })),
        quota: None,
        credits: None,
        updated_at_ms: Some(now as i64),
    };
    let bare = SchedulerEngine::new(scheduler_core::EngineOptions::default());
    assert!(!push_fresh_quota_sample(
        &bare,
        NodeKey::from("codex_vm:vm-ghost"),
        &sample
    ));
}
