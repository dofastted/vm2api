use super::*;

#[test]
fn restart_seed_restores_the_persisted_codex_reading() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let vm = persisted_codex_vm("vm-test", now - 60_000, 52.0, 27.0);

    let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64);

    assert_eq!(seeded, 1);
    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 52.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
    assert!(
        (node.quota_util_7d_pct - 27.0).abs() < 0.01,
        "7d: {}",
        node.quota_util_7d_pct
    );
    assert!(node.quota_reset_7d_at_ms.is_some_and(|r| r > now));
    assert!(
        engine
            .node_quota_samples(NODE_KEY, NODE_KEY)
            .iter()
            .all(Option::is_none)
    );
}

#[test]
fn restart_seed_prefers_the_newer_runtime_row_over_the_vm_record() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let vm = persisted_codex_vm("vm-test", now - 600_000, 52.0, 27.0);
    let newer = persisted_codex_vm("vm-test", now - 60_000, 71.0, 33.0);
    let runtime = json!({
        "vm_id": "vm-test",
        "extra": newer["codex"]["extra"],
        "usage_updated_at": iso(now - 60_000),
    });

    assert_eq!(
        seed_scheduler_from_codex_slots(&engine, [(vm, Some(runtime))], now as i64),
        1
    );
    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 71.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
}

#[test]
fn restart_seed_prefers_a_newer_vm_record_over_a_stale_runtime_row() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let vm = persisted_codex_vm("vm-test", now - 60_000, 71.0, 33.0);
    let older = persisted_codex_vm("vm-test", now - 600_000, 52.0, 27.0);
    let runtime = json!({
        "vm_id": "vm-test",
        "extra": older["codex"]["extra"],
        "usage_updated_at": iso(now - 600_000),
    });

    assert_eq!(
        seed_scheduler_from_codex_slots(&engine, [(vm, Some(runtime))], now as i64),
        1
    );
    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 71.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
}

#[test]
fn restart_seed_keeps_the_vm_reading_over_a_newer_limited_until_only_row() {
    let (engine, _clock) = boot_codex_engine_with_clock();
    let now = engine.now_ms();
    let vm = persisted_codex_vm("vm-test", now - 600_000, 100.0, 40.0);
    let ev = gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
        &scheduler_proto::CodexGrant::default(),
        "vm-test",
        http::StatusCode::TOO_MANY_REQUESTS,
        &http::HeaderMap::new(),
        Some(r#"{"error":{"type":"usage_limit_reached"}}"#),
        now - 60_000,
    )
    .expect("a 429 yields a runtime event");
    let (row, _) = crate::wiring::apply_codex_runtime_event_to_record(None, &ev, now);
    assert!(row.extra.get("codex_limited_until").is_some());
    assert!(row.extra.get("codex_primary_used_percent").is_none());
    assert!(row.usage_updated_at.is_some());
    let row = serde_json::to_value(row).unwrap();

    let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], now as i64);

    assert_eq!(seeded, 1);
    let node = live_node(&engine);
    assert_eq!(node.quota_util_5h_pct, 100.0);
    assert!(gate_reached(&engine));
}

#[test]
fn restart_seed_accepts_sql_only_codex_slot_runtime_window_columns() {
    let (engine, _clock) =
        boot_codex_engine_from_records(&codex_vm_with_account("acct-sql-seed"), None);
    let now = engine.now_ms();
    let reset_7d_ms = now + 2 * 86_400_000 + 12 * 3_600_000;
    let reset_7d_iso = vm2_core::jscompat_local::time::iso_millis(reset_7d_ms as f64).unwrap();
    let sampled_iso = vm2_core::jscompat_local::time::iso_millis((now - 30_000) as f64).unwrap();
    let vm = json!({
        "id": "vm-test",
        "platform": "openai",
        "status": "running",
        "schedulable": true,
        "codex": { "chatgpt_account_id": "acct-sql-seed" }
    });
    let row = json!({
        "vm_id": "vm-test",
        "chatgpt_account_id": "acct-sql-seed",
        "extra": {
            "codex_primary_reset_at": null,
            "codex_secondary_reset_at": null
        },
        "used_7d_pct": 44.0,
        "reset_7d_at": reset_7d_iso,
        "usage_updated_at": sampled_iso
    });

    let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], now as i64);
    assert_eq!(seeded, 1);
    let node = live_node(&engine);
    assert_eq!(node.quota_util_7d_pct, 44.0);
    assert_eq!(node.quota_reset_7d_at_ms, Some(reset_7d_ms));
}

#[test]
fn restart_seed_rebuilds_a_vm_record_that_only_has_the_extra() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let mut vm = persisted_codex_vm("vm-test", now - 60_000, 58.0, 22.0);
    vm["codex"].as_object_mut().unwrap().remove("usage");

    assert_eq!(
        seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64),
        1
    );
    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 58.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
    assert!(
        (node.quota_util_7d_pct - 22.0).abs() < 0.01,
        "7d: {}",
        node.quota_util_7d_pct
    );
}

#[tokio::test]
async fn promotion_reseeds_the_codex_reading_the_old_leader_persisted() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let boot = persisted_codex_vm("vm-test", now - 600_000, 30.0, 10.0);
    assert_eq!(
        seed_scheduler_from_codex_slots(&engine, [(boot, None)], now as i64),
        1
    );

    let newer = persisted_codex_vm("vm-test", now - 60_000, 88.0, 41.0);
    let dir = vms_dir_with("promotion-reseed", &newer);
    let store = unreachable_scheduler_store();

    crate::control_plane::reseed_scheduler_quota_on_promotion(
        &engine,
        &crate::cp_wire::p6r::AccountQuotaBook::new(None),
        &store,
        dir.to_str().unwrap(),
    )
    .await;
    std::fs::remove_dir_all(&dir).ok();

    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 88.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
    assert!(
        (node.quota_util_7d_pct - 41.0).abs() < 0.01,
        "7d: {}",
        node.quota_util_7d_pct
    );
}

#[tokio::test]
async fn startup_seed_waits_for_the_first_topology() {
    let engine = std::sync::Arc::new(SchedulerEngine::new(
        scheduler_core::EngineOptions::default(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
    let now = engine.now_ms();
    let vm = persisted_codex_vm("vm-test", now - 60_000, 63.0, 29.0);
    let dir = vms_dir_with("startup-seed-wait", &vm);

    let seed = tokio::spawn(
        crate::control_plane::seed_scheduler_codex_quota_when_topology_ready(
            std::sync::Arc::clone(&engine),
            unreachable_scheduler_store(),
            dir.to_str().unwrap().to_owned(),
        ),
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !seed.is_finished(),
        "the seed must wait for the first topology"
    );
    engine.bootstrap(codex_bootstrap_request());
    let seeded = tokio::time::timeout(std::time::Duration::from_secs(5), seed)
        .await
        .expect("seed finishes once the topology is applied")
        .unwrap();
    std::fs::remove_dir_all(&dir).ok();

    assert_eq!(seeded, 1);
    let node = live_node(&engine);
    assert!(
        (node.quota_util_5h_pct - 63.0).abs() < 0.01,
        "5h: {}",
        node.quota_util_5h_pct
    );
}

#[test]
fn restart_seed_of_an_elapsed_exhausted_window_keeps_the_gate_open() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let vm = persisted_codex_vm("vm-test", now - 6 * 3_600_000, 100.0, 27.0);

    seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64);

    let node = live_node(&engine);
    assert!(
        !node
            .restrict_reasons
            .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
        "elapsed window must not gate: {:?}",
        node.restrict_reasons
    );
}

#[test]
fn restart_seed_takes_newer_passive_credits_even_when_window_times_tie() {
    let (root, store) = temp_vm_store("p11-seed-credits");
    write_vm(
        &root,
        &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
    );
    let probed_at = CLOCK_T0 - 120_000;
    let (vm_after, probe_row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(probed_at, Some(100.0), Some(100.0), Some((true, false))),
        probed_at as i64,
        CLOCK_T0 as i64,
        None,
    );
    let vm = vm_after.expect("vm.json written");
    assert_eq!(vm["codex"]["credits"]["has_credits"], json!(true));
    let row = passive_frame_into_row(
        Some(probe_row),
        &credits_headers("false", "false"),
        CLOCK_T0 - 60_000,
    );
    assert_eq!(row.credits.as_ref().unwrap()["has_credits"], json!(false));
    let row = serde_json::to_value(row).unwrap();
    std::fs::remove_dir_all(&root).ok();

    let (engine, _clock) = boot_codex_engine_from_records(&vm, Some(&row));
    let seeded = seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(row.clone()))],
        CLOCK_T0 as i64,
    );
    assert_eq!(seeded, 1);
    assert_eq!(live_node(&engine).quota_util_5h_pct, 100.0);
    assert_eq!(
        live_spendable(&engine),
        Some(false),
        "the newer passive credits=false must win over vm.json's older credits=true"
    );
    control_plane_tick(&engine, &vm, Some(&row));

    assert_eq!(live_spendable(&engine), Some(false));
    assert!(
        gate_reached(&engine),
        "after restart and one control-plane tick the 100% gate must stay shut: {:?}",
        live_node(&engine).restrict_reasons
    );
}

#[test]
fn deferred_seed_does_not_stamp_old_credits_with_a_newer_window_time() {
    let (root, store) = temp_vm_store("p11-deferred-seed");
    let vm0 = json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} });
    write_vm(&root, &vm0);
    let (engine, clock) = boot_codex_engine_from_records(&vm0, None);
    let first = CLOCK_T0 - 300_000;
    crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(first, Some(100.0), Some(100.0), Some((true, false))),
        first as i64,
        CLOCK_T0 as i64,
        None,
    );
    clock.advance_ms(1_000);
    let mut traffic = codex_rate_limit_headers("100", "100");
    traffic.extend(credits_headers("false", "false"));
    push_traffic_headers(&engine, &traffic);
    assert_eq!(live_spendable(&engine), Some(false));
    clock.advance_ms(1_000);
    let second = engine.now_ms();
    let (vm_after, row, usage) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(second, Some(100.0), Some(100.0), None),
        second as i64,
        CLOCK_T0 as i64,
        None,
    );
    push_persisted_quota_reading(&engine, "vm-test", &usage, None, second as i64);
    let vm = vm_after.expect("vm.json written");
    std::fs::remove_dir_all(&root).ok();
    assert_eq!(vm["codex"]["credits"]["has_credits"], json!(true));
    clock.advance_ms(1_000);

    seed_scheduler_from_codex_slots(
        &engine,
        [(vm, Some(serde_json::to_value(row).unwrap()))],
        engine.now_ms() as i64,
    );

    assert_eq!(
        live_spendable(&engine),
        Some(false),
        "vm.json's credits are older than the traffic reading and must stay out"
    );
    assert!(gate_reached(&engine));
}

#[test]
fn restart_seed_keeps_the_5h_window_when_the_newer_row_only_has_7d() {
    let (root, store) = temp_vm_store("p13-seed-7d-only");
    write_vm(
        &root,
        &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
    );
    let probed_at = CLOCK_T0 - 120_000;
    let (vm_after, probe_row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(probed_at, Some(100.0), Some(40.0), None),
        probed_at as i64,
        CLOCK_T0 as i64,
        None,
    );
    let vm = vm_after.expect("vm.json written");
    std::fs::remove_dir_all(&root).ok();
    let mut headers = http::HeaderMap::new();
    for (name, value) in [
        ("x-codex-secondary-used-percent", "50"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-after-seconds", "86400"),
    ] {
        headers.insert(
            http::HeaderName::from_static(name),
            http::HeaderValue::from_static(value),
        );
    }
    drop(probe_row);
    let row = passive_frame_into_row(None, &headers, CLOCK_T0 - 60_000);
    let row = serde_json::to_value(row).unwrap();
    let engine = boot_codex_engine();

    let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);

    assert_eq!(seeded, 1);
    let node = live_node(&engine);
    assert_eq!(
        (node.quota_util_5h_pct, node.quota_util_7d_pct),
        (100.0, 50.0),
        "a 7d-only frame must not zero the 5h window"
    );
    assert!(gate_reached(&engine));
}

#[test]
fn a_7d_only_probe_answer_keeps_the_5h_window_before_and_after_restart() {
    let (root, store) = temp_vm_store("p13-probe-7d-only");
    write_vm(
        &root,
        &json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} }),
    );
    let (engine, _clock) = boot_codex_engine_with_clock();
    let first = CLOCK_T0 - 120_000;
    let (_, first_row, usage) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(first, Some(100.0), Some(40.0), None),
        first as i64,
        CLOCK_T0 as i64,
        None,
    );
    push_persisted_quota_reading(&engine, "vm-test", &usage, None, first as i64);
    let second = CLOCK_T0 - 60_000;
    let (vm_after, row, usage) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(second, None, Some(50.0), None),
        second as i64,
        CLOCK_T0 as i64,
        Some(&first_row),
    );
    push_persisted_quota_reading(&engine, "vm-test", &usage, None, second as i64);
    let node = live_node(&engine);
    assert_eq!(
        (node.quota_util_5h_pct, node.quota_util_7d_pct),
        (100.0, 50.0),
        "before restart"
    );
    let vm = vm_after.expect("vm.json written");
    let on_disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(&root).ok();
    assert_eq!(on_disk, vm);
    let row = serde_json::to_value(row).unwrap();
    let restarted = boot_codex_engine();

    seed_scheduler_from_codex_slots(&restarted, [(vm, Some(row))], CLOCK_T0 as i64);

    let node = live_node(&restarted);
    assert_eq!(
        (node.quota_util_5h_pct, node.quota_util_7d_pct),
        (100.0, 50.0),
        "after restart"
    );
}

#[test]
fn weekly_only_plan_retires_exhausted_5h_until_a_newer_window_arrives() {
    use crate::cp_routes::vm_codex::persist_probe_answer_for_test;

    let (root, store) = temp_vm_store("weekly-only-plan");
    write_vm(
        &root,
        &json!({"id":"vm-test", "platform":"openai", "status":"running", "codex":{}}),
    );
    let engine = boot_codex_engine();
    let first = CLOCK_T0 - 120_000;
    let plus = wham_payload(first, Some(100.0), Some(40.0), Some((false, false)));
    let probe = |payload: &Value, at: u64, row: Option<&_>| {
        let at = at as i64;
        let (vm, row, usage) =
            persist_probe_answer_for_test(&store, "vm-test", payload, at, CLOCK_T0 as i64, row);
        let (extra, _) = crate::cp_routes::vm_codex::probe_reading(payload, 200, at);
        let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
        push_grant_quota_reading(&engine, "vm-test", &usage, None, at, &grant, &extra);
        (vm, row)
    };
    let (old_vm, old_row) = probe(&plus, first, None);
    assert!(gate_reached(&engine));

    let second = CLOCK_T0 - 60_000;
    let weekly = json!({"plan_type":"prolite", "rate_limit":{
        "allowed":true, "limit_reached":false,
        "primary_window":{"used_percent":0, "limit_window_seconds":604800,
            "reset_after_seconds":86400, "reset_at":second / 1000 + 86400},
        "secondary_window":null
    }});
    let (_, row) = probe(&weekly, second, Some(&old_row));
    let vm = read_vm(&root, "vm-test");
    let assert_retired = |engine: &SchedulerEngine| {
        let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
        let five = engine.codex_panel_samples(NODE_KEY, &grant)[0];
        assert!(!gate_reached(engine));
        assert_eq!(five.used, None);
        assert_eq!(five.reset, None);
    };
    assert_retired(&engine);
    assert!(vm["codex"]["extra"]["codex_5h_used_percent"].is_null());
    assert!(vm["codex"]["usage"]["limits"]["reset_5h_at"].is_null());
    assert_eq!(row.used_5h_pct, None);
    assert_eq!(row.reset_5h_at, None);
    assert_eq!(row.used_7d_pct, Some(0.0));
    assert_eq!(row.credits, old_row.credits);

    let saved = serde_json::to_value(&row).unwrap();
    for (disk, runtime) in [
        (vm.clone(), saved.clone()),
        (old_vm.unwrap(), saved),
        (vm, serde_json::to_value(&old_row).unwrap()),
    ] {
        let restarted = boot_codex_engine();
        seed_scheduler_from_codex_slots(&restarted, [(disk, Some(runtime))], CLOCK_T0 as i64);
        assert_retired(&restarted);
        push_persisted_quota_reading(
            &restarted,
            "vm-test",
            &refreshed_usage(first, 100.0, 40.0).0,
            None,
            first as i64,
        );
        assert_retired(&restarted);
    }

    let late_frame = passive_frame_into_row(
        Some(row.clone()),
        &codex_rate_limit_headers("100", "40"),
        first,
    );
    assert_eq!(late_frame.used_5h_pct, None);
    assert_eq!(late_frame.reset_5h_at, None);
    let (_, restored) = probe(&plus, CLOCK_T0, Some(&row));
    assert!(gate_reached(&engine));
    let (_, late) = probe(&weekly, second, Some(&restored));
    assert!(gate_reached(&engine));
    assert_eq!(late.used_5h_pct, Some(100.0));
    assert_eq!(late.reset_5h_at, old_row.reset_5h_at);
    let after = read_vm(&root, "vm-test");
    assert_eq!(
        after["codex"]["extra"]["codex_5h_used_percent"].as_f64(),
        Some(100.0)
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn restart_seed_accepts_a_numeric_millisecond_sample_time() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let mut vm = persisted_codex_vm("vm-test", now - 60_000, 52.0, 27.0);
    vm["codex"]["extra"]["codex_usage_updated_at"] = json!((now - 60_000).to_string());
    vm["codex"].as_object_mut().unwrap().remove("usage");

    let seeded = seed_scheduler_from_codex_slots(&engine, [(vm, None)], now as i64);

    assert_eq!(seeded, 1);
    let node = live_node(&engine);
    assert_eq!(
        (node.quota_util_5h_pct, node.quota_util_7d_pct),
        (52.0, 27.0)
    );
}

#[test]
fn restart_seed_skips_unconfigured_and_non_codex_slots() {
    let engine = boot_codex_engine();
    let now = engine.now_ms();
    let ghost = persisted_codex_vm("vm-ghost", now - 60_000, 52.0, 27.0);
    let claude = json!({ "id": "vm-test", "claude": { "account_uuid": "a" } });

    let seeded =
        seed_scheduler_from_codex_slots(&engine, [(ghost, None), (claude, None)], now as i64);

    assert_eq!(seeded, 0);
    assert_eq!(live_node(&engine).quota_util_5h_pct, 0.0);
}
