use super::sample::{
    push_fresh_quota_sample, push_persisted_quota_reading, quota_telemetry_from_sample,
};
use super::*;
use serde_json::json;

mod credits;
mod probes;
mod restart;

const NODE_KEY: &str = "codex_vm:vm-test";
const CLOCK_T0: u64 = 1_800_000_000_000;

fn boot_codex_engine() -> SchedulerEngine {
    boot_codex_engine_with_clock().0
}

fn boot_codex_engine_with_clock() -> (SchedulerEngine, std::sync::Arc<scheduler_core::ManualClock>)
{
    let clock = std::sync::Arc::new(scheduler_core::ManualClock::new(CLOCK_T0));
    let engine = SchedulerEngine::with_clock(
        scheduler_core::EngineOptions::default(),
        std::sync::Arc::clone(&clock) as std::sync::Arc<dyn scheduler_core::Clock>,
    );
    engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
    engine.bootstrap(codex_bootstrap_request());
    (engine, clock)
}

fn boot_codex_engine_from_records(
    vm: &Value,
    runtime: Option<&Value>,
) -> (SchedulerEngine, std::sync::Arc<scheduler_core::ManualClock>) {
    let clock = std::sync::Arc::new(scheduler_core::ManualClock::new(CLOCK_T0));
    let engine = SchedulerEngine::with_clock(
        scheduler_core::EngineOptions::default(),
        std::sync::Arc::clone(&clock) as std::sync::Arc<dyn scheduler_core::Clock>,
    );
    engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
    let routing = json!({});
    let mut codex_runtime = HashMap::new();
    if let Some(rt) = runtime {
        codex_runtime.insert(vm["id"].as_str().unwrap().to_owned(), rt.clone());
    }
    let input = vm2_schedcfg::TopologyInput {
        vms: vm2_schedcfg::list_vms(std::slice::from_ref(vm), &routing, CLOCK_T0 as f64),
        codex_runtime,
        routing,
        config_version: 1,
        now_ms: CLOCK_T0 as f64,
        ..Default::default()
    };
    let snapshot = vm2_schedcfg::build_config_snapshot(&input)
        .config_snapshot()
        .expect("built topology decodes");
    assert!(
        snapshot
            .nodes
            .iter()
            .any(|n| n.node_key.as_str() == format!("codex_vm:{}", vm["id"].as_str().unwrap())),
        "the builder made the Codex node"
    );
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-quota-reval-built"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: snapshot,
        ..Default::default()
    });
    (engine, clock)
}

fn codex_vm_with_account(account: &str) -> Value {
    json!({
        "id": "vm-test",
        "platform": "openai",
        "status": "running",
        "schedulable": true,
        "codex": { "chatgpt_account_id": account },
    })
}

fn passive_runtime_row(now_ms: u64, used_5h: &str, used_7d: &str) -> Value {
    let headers = codex_rate_limit_headers(used_5h, used_7d);
    let ev = gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
        &scheduler_proto::CodexGrant::default(),
        "vm-test",
        http::StatusCode::OK,
        &headers,
        None,
        now_ms,
    )
    .expect("passive frame yields a runtime event");
    let (rec, _) = crate::wiring::apply_codex_runtime_event_to_record(None, &ev, now_ms);
    assert!(rec.chatgpt_account_id.is_none());
    serde_json::to_value(rec).unwrap()
}

fn codex_rate_limit_headers(used_5h: &str, used_7d: &str) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    for (name, value) in [
        ("x-codex-primary-used-percent", used_5h),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-after-seconds", "3600"),
        ("x-codex-secondary-used-percent", used_7d),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-after-seconds", "86400"),
    ] {
        headers.insert(
            http::HeaderName::from_static(name),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    headers
}

fn push_traffic_headers(engine: &SchedulerEngine, headers: &http::HeaderMap) {
    let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
    gateway_upstream::FailoverRunner::apply_codex_response_on(
        engine,
        None,
        NodeKey::from(NODE_KEY),
        ("vm-test", &grant),
        http::StatusCode::OK,
        headers,
        None,
    );
}

fn codex_bootstrap_request() -> scheduler_proto::BootstrapRequest {
    scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-quota-reval-test"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: scheduler_proto::ConfigSnapshot {
            config_version: 1,
            nodes: vec![scheduler_proto::BackendNodeConfig {
                node_key: NodeKey::from(NODE_KEY),
                node_type: NodeType::CodexVm,
                node_id: CompactString::const_new("vm-test"),
                provider: scheduler_proto::Provider::Openai,
                protocol: Some(CompactString::const_new("openai")),
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
                weight_tier: 5,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: scheduler_proto::NodeCapacityConfig {
                    max_concurrency: 8,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: Some(NodeKey::from(NODE_KEY)),
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
            }],
            pools: vec![scheduler_proto::PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![scheduler_proto::PoolMemberConfig {
                    node_key: NodeKey::from(NODE_KEY),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("vm-test"),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    }
}

fn unreachable_scheduler_store() -> std::sync::Arc<gateway_store::SchedulerPersistenceStore> {
    let pool = gateway_store::build_pg_pool("postgres://127.0.0.1:1/nonexistent", 1)
        .expect("lazy deadpool");
    std::sync::Arc::new(gateway_store::SchedulerPersistenceStore::new(
        gateway_store::StoreDatabase::Postgres(pool),
    ))
}

fn vms_dir_with(tag: &str, vm: &Value) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("codex-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let id = vm["id"].as_str().unwrap();
    std::fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_vec(vm).unwrap(),
    )
    .unwrap();
    dir
}

fn push_passive_reading(
    engine: &SchedulerEngine,
    util_5h: f32,
    util_7d: f32,
    reset_5h_at_ms: Option<u64>,
    reset_7d_at_ms: Option<u64>,
) {
    let source = TelemetrySource::DataPlane;
    engine.update_telemetry_from_at(
        source,
        TelemetryBatchRequest {
            source,
            nodes: vec![NodeTelemetryUpdate {
                node_key: NodeKey::from(NODE_KEY),
                quota_util_5h_pct: Some(util_5h),
                quota_util_7d_pct: Some(util_7d),
                quota_reset_5h_at_ms: reset_5h_at_ms.map(Some),
                quota_reset_7d_at_ms: reset_7d_at_ms.map(Some),
                ..Default::default()
            }],
        },
        engine.now_ms(),
        &engine.config_snapshot().codex_grant(NODE_KEY).unwrap(),
    );
}

fn iso(ms: u64) -> String {
    vm2_store::jscompat_local::iso_from_ms(ms as i64)
}

fn live_node(engine: &SchedulerEngine) -> scheduler_proto::ipc::LiveNodeSnapshot {
    engine
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key.as_str() == NODE_KEY)
        .expect("node present")
}

fn refreshed_usage(now_ms: u64, used_5h: f64, used_7d: f64) -> (Value, Value) {
    let now_s = (now_ms / 1000) as i64;
    let (_, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
        &json!({
            "primary_window": {
                "used_percent": used_5h, "limit_window_seconds": 18000,
                "reset_after_seconds": 3600, "reset_at": now_s + 3600,
            },
            "secondary_window": {
                "used_percent": used_7d, "limit_window_seconds": 604800,
                "reset_after_seconds": 86400, "reset_at": now_s + 86400,
            },
        }),
        now_ms as i64,
    );
    let credits = json!({
        "has_credits": true, "unlimited": false, "balance": "12.5",
        "fetched_at": iso(now_ms),
    });
    (usage, credits)
}

fn gate_reached(engine: &SchedulerEngine) -> bool {
    live_node(engine)
        .restrict_reasons
        .contains(&scheduler_proto::RestrictReason::QuotaGateReached)
}

fn persisted_codex_vm(id: &str, now_ms: u64, used_5h: f64, used_7d: f64) -> Value {
    let now_s = (now_ms / 1000) as i64;
    let (extra, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
        &json!({
            "primary_window": {
                "used_percent": used_5h, "limit_window_seconds": 18000,
                "reset_after_seconds": 3600, "reset_at": now_s + 3600,
            },
            "secondary_window": {
                "used_percent": used_7d, "limit_window_seconds": 604800,
                "reset_after_seconds": 86400, "reset_at": now_s + 86400,
            },
        }),
        now_ms as i64,
    );
    json!({
        "id": id,
        "platform": "openai",
        "codex": { "extra": extra, "usage": usage },
    })
}

fn temp_vm_store(tag: &str) -> (std::path::PathBuf, vm2_slot::vm_file::VmStore) {
    let root = std::env::temp_dir().join(format!("codex-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(root.join("vms")).unwrap();
    let store = vm2_slot::vm_file::VmStore::new(
        root.to_string_lossy().into_owned(),
        std::sync::Arc::new(vm2_slot::util::FixedClock(CLOCK_T0 as i64)),
    );
    (root, store)
}

fn write_vm(root: &std::path::Path, vm: &Value) {
    let id = vm["id"].as_str().unwrap();
    std::fs::write(
        root.join("vms").join(format!("{id}.json")),
        serde_json::to_vec(vm).unwrap(),
    )
    .unwrap();
}

fn read_vm(root: &std::path::Path, id: &str) -> Value {
    serde_json::from_slice(&std::fs::read(root.join("vms").join(format!("{id}.json"))).unwrap())
        .unwrap()
}

fn wham_payload(
    sampled_at_ms: u64,
    used_5h: Option<f64>,
    used_7d: Option<f64>,
    credits: Option<(bool, bool)>,
) -> Value {
    let now_s = (sampled_at_ms / 1000) as i64;
    let mut rate_limit = serde_json::Map::new();
    if let Some(p) = used_5h {
        rate_limit.insert(
            "primary_window".into(),
            json!({ "used_percent": p, "limit_window_seconds": 18000,
                    "reset_after_seconds": 3600, "reset_at": now_s + 3600 }),
        );
    }
    if let Some(p) = used_7d {
        rate_limit.insert(
            "secondary_window".into(),
            json!({ "used_percent": p, "limit_window_seconds": 604800,
                    "reset_after_seconds": 86400, "reset_at": now_s + 86400 }),
        );
    }
    let mut payload = json!({ "rate_limit": Value::Object(rate_limit) });
    if let Some((has, unlimited)) = credits {
        payload["credits"] =
            json!({ "has_credits": has, "unlimited": unlimited, "balance": "9.5" });
    }
    payload
}

fn passive_frame_into_row(
    row: Option<vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord>,
    headers: &http::HeaderMap,
    observed_at_ms: u64,
) -> vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
    let ev = gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
        &scheduler_proto::CodexGrant::default(),
        "vm-test",
        http::StatusCode::OK,
        headers,
        None,
        observed_at_ms,
    )
    .expect("passive frame yields a runtime event");
    crate::wiring::apply_codex_runtime_event_to_record(row, &ev, CLOCK_T0 + 2 * 86_400_000).0
}

fn credits_headers(has_credits: &str, unlimited: &str) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "x-codex-credits-has-credits",
        http::HeaderValue::from_str(has_credits).unwrap(),
    );
    headers.insert(
        "x-codex-credits-unlimited",
        http::HeaderValue::from_str(unlimited).unwrap(),
    );
    headers
}

fn control_plane_tick(engine: &SchedulerEngine, vm: &Value, runtime: Option<&Value>) {
    let routing = json!({});
    let mut codex_runtime = HashMap::new();
    if let Some(rt) = runtime {
        codex_runtime.insert(vm["id"].as_str().unwrap().to_owned(), rt.clone());
    }
    let now = engine.now_ms() as f64;
    let input = vm2_schedcfg::TopologyInput {
        vms: vm2_schedcfg::list_vms(std::slice::from_ref(vm), &routing, now),
        codex_runtime,
        routing,
        config_version: 1,
        now_ms: now,
        ..Default::default()
    };
    let live_ctx = vm2_schedcfg::telemetry::LiveCtx::default();
    let slot_live = |_: &Value| vm2_schedcfg::telemetry::SlotLive::default();
    let gemini_external = |_: &str, _: &str| 0.0;
    let batch = vm2_schedcfg::telemetry::build_telemetry_batch(
        &input,
        &vm2_schedcfg::telemetry::BatchLive {
            ipv6_enabled: false,
            proxy_pool: None,
            ctx: &live_ctx,
            omit_codex_dynamic: true,
            slot_live: &slot_live,
            gemini_external: &gemini_external,
        },
    );
    let nodes: Vec<NodeTelemetryUpdate> = batch
        .into_iter()
        .map(|u| serde_json::from_value(u).expect("telemetry decodes"))
        .collect();
    assert!(nodes.iter().any(|n| n.node_key.as_str() == NODE_KEY));
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes,
        },
    );
}

fn live_spendable(engine: &SchedulerEngine) -> Option<bool> {
    engine
        .config_snapshot()
        .get_node_rt(NODE_KEY)
        .expect("node runtime")
        .inner
        .lock()
        .has_spendable_credits_live
}

mod merge_rule_e2e {
    use super::*;

    mod round5;
    mod round8;

    fn header_map(pairs: &[(&str, &str)]) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                http::HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    fn passive_event(
        headers: &http::HeaderMap,
        observed_at_ms: u64,
    ) -> gateway_upstream::quota_headers::CodexRuntimePersistEvent {
        gateway_upstream::quota_headers::extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-test",
            http::StatusCode::OK,
            headers,
            None,
            observed_at_ms,
        )
        .expect("passive frame yields a runtime event")
    }

    fn blank_vm() -> Value {
        json!({ "id": "vm-test", "platform": "openai", "status": "running", "codex": {} })
    }

    fn windows(engine: &SchedulerEngine) -> (f32, f32) {
        let node = live_node(engine);
        (node.quota_util_5h_pct, node.quota_util_7d_pct)
    }

    #[test]
    fn legacy_usage_seeds_when_extra_is_empty() {
        let (engine, _) = boot_codex_engine_with_clock();
        let mut vm = persisted_codex_vm("vm-test", CLOCK_T0 - 60_000, 78.0, 32.0);
        vm["codex"]["extra"] = json!({});
        seed_scheduler_from_codex_slots(&engine, [(vm, None)], CLOCK_T0 as i64);
        assert_eq!(windows(&engine), (78.0, 32.0));
    }

    #[test]
    fn a_probe_without_credits_keeps_the_newer_passive_credits_through_restart() {
        let (root, store) = temp_vm_store("r4-p11-credits");
        write_vm(&root, &blank_vm());
        let t0 = CLOCK_T0 - 300_000;
        let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(t0, Some(100.0), Some(100.0), Some((true, false))),
            t0 as i64,
            t0 as i64,
            None,
        );
        let row = passive_frame_into_row(
            Some(row),
            &credits_headers("false", "false"),
            CLOCK_T0 - 200_000,
        );
        let t2 = CLOCK_T0 - 100_000;
        let (vm_after, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(t2, Some(100.0), Some(100.0), None),
            t2 as i64,
            t2 as i64,
            Some(&row),
        );
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(
            row.credits.as_ref().map(|c| c["has_credits"].clone()),
            Some(json!(false)),
            "a probe without credits must leave the row's newer credits alone"
        );
        let vm = vm_after.expect("vm.json written");
        let row = serde_json::to_value(row).unwrap();
        let (engine, _clock) = boot_codex_engine_from_records(&vm, Some(&row));

        seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);

        assert_eq!(live_spendable(&engine), Some(false));
        assert!(
            gate_reached(&engine),
            "100% with no spendable credits stays shut"
        );
    }

    #[test]
    fn a_probe_window_sampled_between_two_readings_lands_on_disk_and_row() {
        let (root, store) = temp_vm_store("r4-p12-probe");
        write_vm(&root, &blank_vm());
        let t0 = CLOCK_T0 - 300_000;
        let t1 = CLOCK_T0 - 200_000;
        let t2 = CLOCK_T0 - 100_000;
        let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(t0, Some(100.0), Some(40.0), None),
            t0 as i64,
            t0 as i64,
            None,
        );
        let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(t2, None, Some(50.0), None),
            t2 as i64,
            t2 as i64,
            Some(&row),
        );
        let (vm_after, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(t1, Some(30.0), None, None),
            t1 as i64,
            t2 as i64,
            Some(&row),
        );
        std::fs::remove_dir_all(&root).ok();
        let vm = vm_after.expect("vm.json read");
        let disk = |id: &str| {
            vm2_schedcfg::codex::codex_window_reading(&vm["codex"]["extra"], id)
                .and_then(|w| w.used_percent)
        };
        assert_eq!(
            (disk("5h"), disk("7d")),
            (Some(30.0), Some(50.0)),
            "vm.json"
        );
        assert_eq!(
            (row.used_5h_pct, row.used_7d_pct),
            (Some(30.0), Some(50.0)),
            "row"
        );

        let row = serde_json::to_value(row).unwrap();
        let engine = boot_codex_engine();
        seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);
        assert_eq!(windows(&engine), (30.0, 50.0));
        assert!(!gate_reached(&engine));
    }

    #[test]
    fn a_passive_window_sampled_between_two_frames_lands_on_the_row() {
        let t0 = CLOCK_T0 - 300_000;
        let t1 = CLOCK_T0 - 200_000;
        let t2 = CLOCK_T0 - 100_000;
        let row = passive_frame_into_row(None, &codex_rate_limit_headers("100", "40"), t0);
        let only_7d = header_map(&[
            ("x-codex-secondary-used-percent", "50"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-after-seconds", "86400"),
        ]);
        let row = passive_frame_into_row(Some(row), &only_7d, t2);
        let only_5h = header_map(&[
            ("x-codex-primary-used-percent", "30"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-after-seconds", "3600"),
        ]);
        let row = passive_frame_into_row(Some(row), &only_5h, t1);
        assert_eq!((row.used_5h_pct, row.used_7d_pct), (Some(30.0), Some(50.0)));

        let engine = boot_codex_engine();
        let vm = blank_vm();
        seed_scheduler_from_codex_slots(
            &engine,
            [(vm, Some(serde_json::to_value(row).unwrap()))],
            CLOCK_T0 as i64,
        );
        assert_eq!(windows(&engine), (30.0, 50.0));
    }

    #[test]
    fn frames_that_swap_roles_within_one_batch_keep_the_5h_after_restart() {
        let first = passive_event(&codex_rate_limit_headers("100", "40"), CLOCK_T0 - 2_000);
        let second = passive_event(
            &header_map(&[
                ("x-codex-primary-used-percent", "45"),
                ("x-codex-primary-window-minutes", "10080"),
                ("x-codex-primary-reset-after-seconds", "86400"),
            ]),
            CLOCK_T0 - 1_000,
        );
        let mut pending = first;
        crate::wiring::merge_codex_runtime_event(&mut pending, second);
        let (row, _) = crate::wiring::apply_codex_runtime_event_to_record(None, &pending, CLOCK_T0);
        assert_eq!(
            (row.used_5h_pct, row.used_7d_pct),
            (Some(100.0), Some(45.0))
        );

        let engine = boot_codex_engine();
        seed_scheduler_from_codex_slots(
            &engine,
            [(blank_vm(), Some(serde_json::to_value(row).unwrap()))],
            CLOCK_T0 as i64,
        );
        assert_eq!(windows(&engine), (100.0, 45.0));
        assert!(gate_reached(&engine));
    }

    #[test]
    fn a_7d_window_moving_from_primary_to_secondary_seeds_the_newer_value() {
        let row = passive_frame_into_row(
            None,
            &header_map(&[
                ("x-codex-primary-used-percent", "20"),
                ("x-codex-primary-window-minutes", "10080"),
                ("x-codex-primary-reset-after-seconds", "86400"),
            ]),
            CLOCK_T0 - 2_000,
        );
        let row = passive_frame_into_row(
            Some(row),
            &header_map(&[
                ("x-codex-secondary-used-percent", "100"),
                ("x-codex-secondary-window-minutes", "10080"),
                ("x-codex-secondary-reset-after-seconds", "86400"),
            ]),
            CLOCK_T0 - 1_000,
        );
        assert_eq!(row.used_7d_pct, Some(100.0));

        let engine = boot_codex_engine();
        seed_scheduler_from_codex_slots(
            &engine,
            [(blank_vm(), Some(serde_json::to_value(row).unwrap()))],
            CLOCK_T0 as i64,
        );
        assert_eq!(windows(&engine).1, 100.0);
        assert!(gate_reached(&engine));
    }

    #[test]
    fn a_new_account_does_not_inherit_the_old_accounts_windows() {
        let (root, store) = temp_vm_store("r4-p14-account");
        let mut vm = codex_vm_with_account("acct-fixture-a");
        write_vm(&root, &vm);
        let t0 = CLOCK_T0 - 300_000;
        let (_, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(t0, Some(100.0), Some(40.0), None),
            t0 as i64,
            t0 as i64,
            None,
        );
        vm = read_vm(&root, "vm-test");
        vm["codex"]["chatgpt_account_id"] = json!("acct-fixture-b");
        write_vm(&root, &vm);
        let t1 = CLOCK_T0 - 100_000;
        let (vm_after, row, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(t1, None, Some(20.0), None),
            t1 as i64,
            t1 as i64,
            Some(&row),
        );
        std::fs::remove_dir_all(&root).ok();
        let vm = vm_after.expect("vm.json written");
        assert_eq!(
            vm2_schedcfg::codex::codex_window_reading(&vm["codex"]["extra"], "5h")
                .and_then(|w| w.used_percent),
            None,
            "vm.json must not carry account A's 5h into account B"
        );
        assert_eq!(
            row.used_5h_pct, None,
            "the row must not carry account A's 5h"
        );
        let row = serde_json::to_value(row).unwrap();
        let (engine, _clock) = boot_codex_engine_from_records(&vm, Some(&row));

        seed_scheduler_from_codex_slots(&engine, [(vm, Some(row))], CLOCK_T0 as i64);

        assert_eq!(windows(&engine), (0.0, 20.0));
        assert!(!gate_reached(&engine));
    }

    #[test]
    fn a_probe_written_a_millisecond_after_sampling_replaces_a_future_record() {
        let (root, store) = temp_vm_store("r4-p21-disk");
        write_vm(&root, &blank_vm());
        let skewed = CLOCK_T0 + 86_400_000;
        crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(skewed, Some(100.0), Some(40.0), None),
            skewed as i64,
            CLOCK_T0 as i64,
            None,
        );
        let sampled = CLOCK_T0 + 60_000;

        crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(sampled, Some(31.0), Some(12.0), None),
            sampled as i64,
            sampled as i64 + 1,
            None,
        );

        let on_disk = read_vm(&root, "vm-test");
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(
            vm2_schedcfg::codex::codex_window_reading(&on_disk["codex"]["extra"], "5h")
                .and_then(|w| w.used_percent),
            Some(31.0)
        );
    }

    #[test]
    fn the_seed_does_not_prefer_a_future_stamped_row_over_a_normal_record() {
        let (root, store) = temp_vm_store("r4-p21-seed");
        write_vm(&root, &blank_vm());
        let sampled = CLOCK_T0 - 1_000;
        let (vm_after, _, _) = crate::cp_routes::vm_codex::persist_probe_answer_for_test(
            &store,
            "vm-test",
            &wham_payload(sampled, Some(31.0), Some(12.0), None),
            sampled as i64,
            sampled as i64,
            None,
        );
        std::fs::remove_dir_all(&root).ok();
        let row = passive_frame_into_row(
            None,
            &codex_rate_limit_headers("100", "40"),
            CLOCK_T0 + 86_400_000,
        );
        let engine = boot_codex_engine();

        seed_scheduler_from_codex_slots(
            &engine,
            [(vm_after.unwrap(), Some(serde_json::to_value(row).unwrap()))],
            CLOCK_T0 as i64,
        );

        assert_eq!(windows(&engine), (31.0, 12.0));
    }

    mod timestamps {
        use super::*;

        #[test]
        fn a_future_credits_heartbeat_does_not_overwrite_newer_traffic_credits() {
            let vm = json!({
                "id": "vm-test", "platform": "openai", "status": "running",
                "codex": {
                    "chatgpt_account_id": "acct-fixture-4",
                    "extra": { "codex_quota_account": vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account("acct-fixture-4")) },
                    "credits": { "has_credits": true, "unlimited": false,
                                 "fetched_at": iso(CLOCK_T0 + 86_400_000) },
                },
            });
            let (engine, clock) = boot_codex_engine_from_records(&vm, None);
            push_traffic_headers(&engine, &codex_rate_limit_headers("100", "100"));
            clock.advance_ms(1_000);
            control_plane_tick(&engine, &vm, None);
            clock.advance_ms(1_000);
            let mut traffic = codex_rate_limit_headers("100", "100");
            traffic.extend(credits_headers("false", "false"));
            push_traffic_headers(&engine, &traffic);
            assert_eq!(live_spendable(&engine), Some(false));
            clock.advance_ms(1_000);

            control_plane_tick(&engine, &vm, None);

            assert_eq!(live_spendable(&engine), Some(false));
            assert!(gate_reached(&engine));
        }

        #[test]
        fn a_clock_rollback_does_not_block_later_probes() {
            let (engine, clock) = boot_codex_engine_with_clock();
            let (before, _) = refreshed_usage(CLOCK_T0, 100.0, 40.0);
            push_persisted_quota_reading(&engine, "vm-test", &before, None, CLOCK_T0 as i64);
            assert!(gate_reached(&engine));
            clock.set(CLOCK_T0 - 3_600_000);
            clock.advance_ms(60_000);
            let now = engine.now_ms();
            let (after, _) = refreshed_usage(now, 30.0, 12.0);

            push_persisted_quota_reading(&engine, "vm-test", &after, None, now as i64);

            assert_eq!(windows(&engine), (30.0, 12.0));
        }

        #[test]
        fn a_numeric_string_credits_fetch_time_orders_the_control_plane_reading() {
            let vm = json!({
                "id": "vm-test", "platform": "openai", "status": "running",
                "codex": {
                    "chatgpt_account_id": "acct-fixture-5",
                    "extra": { "codex_quota_account": vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account("acct-fixture-5")) },
                    "credits": { "has_credits": false, "unlimited": false,
                                 "fetched_at": (CLOCK_T0 + 30_000).to_string() },
                },
            });
            let (engine, clock) = boot_codex_engine_from_records(&vm, None);
            let (usage, credits) = refreshed_usage(CLOCK_T0, 100.0, 100.0);
            push_persisted_quota_reading(
                &engine,
                "vm-test",
                &usage,
                Some(&credits),
                CLOCK_T0 as i64,
            );
            assert_eq!(live_spendable(&engine), Some(true));
            clock.advance_ms(60_000);

            control_plane_tick(&engine, &vm, None);

            assert_eq!(live_spendable(&engine), Some(false));
            assert!(gate_reached(&engine));
        }
    }
}
