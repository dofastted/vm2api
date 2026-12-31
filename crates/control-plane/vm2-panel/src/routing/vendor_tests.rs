use super::*;
use gateway_store::{FleetSnapshotStore, RoutingSnapshot, RuntimeViewConfig, RuntimeViewStore};

struct TestGateway(Arc<RuntimeViewStore>);

#[async_trait]
impl RoutingHooks for TestGateway {
    fn scheduler_reload(&self, _: &Value, _: &Value) {
        self.0.reload_routing_now();
    }
    async fn loaded_routing(&self, _: bool) -> Option<Arc<RoutingSnapshot>> {
        Some(self.0.routing())
    }
    async fn gemini_apply(&self, policy: &Value) -> Result<(f64, f64), String> {
        if self.0.routing().raw["vendors"]["google"]["scheduler"]["strategy"] == "cache_first" {
            assert_eq!(policy["pool"]["strategy"], "balanced");
        }
        Ok((1., 1.))
    }
}

fn alternate(key: &str, value: &Value) -> Value {
    match key {
        "strategy" => json!("fill"),
        "credential_health" => json!("shadow"),
        "delivery_mode" => json!("verified"),
        "outbound_session" => json!("passthrough"),
        "session_overflow_policy" => json!("strict"),
        "reject_foreign_session" => json!("observe"),
        "foreign_session_retention_days" => json!(30),
        "prompt_policy" => json!({"preset":"zero"}),
        "acp_spec" => json!({"acp_admission_v1":true}),
        "side_request_block_list" => json!(["/v1internal:example"]),
        "rules" => json!([{"kind":"local","prefix":"abcd","regex":""}]),
        "words" | "allow" | "prompts" | "cache_models" | "models" | "vm_ids" => json!(["sample"]),
        "kinds" => json!({"home":true}),
        "sticky_escape_error_rate" => json!(0.3),
        "cancel_drain_timeout_ms" => json!(3000),
        "outbound_mode" => json!("unofficial"),
        _ if value.is_boolean() => json!(value == false),
        _ if value.is_null() => json!(2),
        _ if value.is_string() => json!("example"),
        _ => json!(value.as_f64().unwrap() as u64 + 1),
    }
}

fn leaves(value: &Value, prefix: &str, out: &mut Vec<String>) {
    if let Some(obj) = value.as_object().filter(|_| {
        !prefix.ends_with("/kinds")
            && !prefix.ends_with("/acp_spec")
            && !prefix.ends_with("/prompt_policy")
    }) {
        for (key, v) in obj {
            leaves(v, &format!("{prefix}/{key}"), out);
        }
    } else {
        out.push(prefix.into());
    }
}

#[tokio::test]
async fn every_vendor_field_round_trips_through_a_live_snapshot_in_isolation() {
    let template =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config/routing.json");
    let doc = serde_json::from_slice(&std::fs::read(template).unwrap()).unwrap();
    let (rt, gateway) = routing_fixture("routing", doc);
    for invalid in [
        json!({"enabled":1}),
        json!({"value":0}),
        json!({"value":4097}),
        json!({"value":2.5}),
        json!({"mode":"no_raise"}),
        json!({"mode":"raise"}),
        json!({"no_raise":true}),
    ] {
        assert_eq!(
            rt.put(json!({"compatibility":{"min_max_tokens":invalid}}))
                .await
                .unwrap_err()
                .status,
            400
        );
    }
    for patch in [
        json!({"enabled":false}),
        json!({"value":256}),
        json!({"mode":"preserve"}),
    ] {
        rt.put(json!({"compatibility":{"min_max_tokens":patch}}))
            .await
            .unwrap();
    }
    assert_eq!(
        rt.current()["compatibility"]["min_max_tokens"],
        json!({"enabled":false,"value":256,"mode":"preserve"})
    );
    assert_eq!(
        rt.current()["compatibility"]["home_path_unify"],
        json!(true)
    );
    assert_eq!(
        rt.view().await["data"]["compatibility"]["home_path_unify"],
        json!(true)
    );
    assert_eq!(
        rt.put(json!({"compatibility":{"home_path_unify":"yes"}}))
            .await
            .unwrap_err()
            .status,
        400
    );
    rt.put(json!({"compatibility":{"home_path_unify":false}}))
        .await
        .unwrap();
    assert_eq!(
        rt.view().await["data"]["compatibility"]["home_path_unify"],
        json!(false)
    );
    // Nullish `home_path_unify` defaults back to `true` (matching `cch_enabled` and
    // `materialize_remote_images`).
    rt.put(json!({"compatibility":{"home_path_unify":Value::Null}}))
        .await
        .unwrap();
    assert_eq!(
        rt.current()["compatibility"]["home_path_unify"],
        json!(true)
    );
    assert_eq!(
        rt.view().await["data"]["compatibility"]["home_path_unify"],
        json!(true)
    );
    rt.put(json!({"compatibility":{"home_path_unify":false}}))
        .await
        .unwrap();
    rt.put(json!({"compatibility":{"home_path_unify":true}}))
        .await
        .unwrap();
    assert_eq!(
        rt.view().await["data"]["compatibility"]["home_path_unify"],
        json!(true)
    );
    for vendor in vendors::NAMES {
        assert_eq!(rt.put(json!({"vendors":{(vendor):{"scheduler":{"unbound_idle_first_window_seconds":120}}}})).await.unwrap_err().status, 400);
        let max = if vendor == "openai" { 256 } else { 20 };
        for key in ["max_primary_sessions", "max_subagents_per_session"] {
            if rt.current()["vendors"][vendor]["scheduler"]
                .get(key)
                .is_none()
            {
                continue;
            }
            let put =
                |value: Value| rt.put(json!({"vendors":{(vendor):{"scheduler":{(key):value}}}}));
            put(json!(max)).await.unwrap();
            assert_eq!(
                put(json!(max + 1)).await.unwrap_err().status,
                400,
                "{vendor} {key}"
            );
            assert_eq!(
                rt.view().await["data"]["vendors"][vendor]["scheduler"][key],
                max
            );
            let saved = config::load_vendor_routing(&rt.path).unwrap();
            assert_eq!(saved["vendors"][vendor]["scheduler"][key], max);
            assert_eq!(
                gateway.0.routing().raw["vendors"][vendor]["scheduler"][key],
                max
            );
            put(Value::Null).await.unwrap();
        }
        for section in ["vendors", "health_probe"] {
            let mut paths = Vec::new();
            leaves(&rt.current()[section][vendor], "", &mut paths);
            paths.sort_by_key(|path| path != "/redaction/words");
            for path in paths {
                let old = rt.view().await["data"].clone();
                let previous = old[section][vendor].pointer(&path).unwrap();
                let key = path.rsplit('/').next().unwrap();
                let value = alternate(key, previous);
                let mut patch = value.clone();
                for field in path[1..].split('/').rev() {
                    patch = json!({(field):patch});
                }
                let response = rt
                    .put(json!({(section):{(vendor):patch}}))
                    .await
                    .unwrap_or_else(|e| panic!("{section}/{vendor}{path}: {e:?}"));
                assert_eq!(response["applied"], true, "{section}/{vendor}{path}");
                let current = response[section][vendor].pointer(&path).unwrap();
                assert_ne!(current, previous, "{section}/{vendor}{path}");
                for other in vendors::NAMES.into_iter().filter(|&other| other != vendor) {
                    assert_eq!(
                        response[section][other], old[section][other],
                        "{section}/{vendor}{path} changed {other}"
                    );
                }
            }
        }
        let presets = rt.view().await["data"]["capacity_presets"][vendor].clone();
        let mut custom = presets["high_concurrency"].clone();
        let plan = custom.as_object().unwrap().keys().next().unwrap().clone();
        custom[&plan]["max_concurrency"] = json!(1);
        for (expected, values) in [
            ("high_concurrency", &presets["high_concurrency"]),
            ("custom", &custom),
            ("standard", &presets["standard"]),
        ] {
            let result=rt.put(json!({"capacity_action":"save","capacity_vendor":vendor,"capacity_defaults":values})).await.unwrap();
            for other in vendors::NAMES {
                assert_eq!(
                    result["capacity_presets"][other]["current"],
                    if vendor == other {
                        expected
                    } else {
                        "standard"
                    }
                );
            }
        }
    }
    assert_eq!(
        rt.current()["vendors"]["google"]["scheduler"]["strategy"],
        "fill"
    );
    let receipt = rt
        .put(json!({"vendors":{"google":{"scheduler":{"strategy":"cache_first"}}}}))
        .await
        .unwrap();
    assert_eq!(receipt["gemini_sync"]["ok"], true);
    assert_eq!(
        receipt["vendors"]["google"]["scheduler"]["strategy"],
        "cache_first"
    );
    assert_eq!(
        rt.put(json!({"health_probe":{"google":{"fail_closed":true}}}))
            .await
            .unwrap_err()
            .status,
        400
    );
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[test]
fn migration_freezes_legacy_inheritance_before_normalization_and_only_writes_once() {
    let path = std::env::temp_dir().join(format!("vendor-migration-{}.json", std::process::id()));
    let sample = json!({"pool":{"strategy":"cache_first","queue_max":17,"session_busy_wait_ms":0},"failover":{"total_retry_deadline_ms":155000,"same_account_retry_max_hop_ms":0},"codex":{"pool":{"strategy":"fill","queue_timeout_ms":3300},"quota":{"account_max_concurrency":7}},"sticky":{"enabled":false},"gemini":{"attach_native_side_requests":false,"pool":{"strategy":null,"max_queue":0},"sticky":{"enabled":true,"ttl_seconds":90}},"health_probe":{"realtime_probe":false,"match":{"max_tokens":20}}});
    let mut sample = sample;
    sample["compatibility"]["min_max_tokens"] = json!({"mode":"no_raise","enabled":false});
    sample["pool"]["unbound_idle_first_window_seconds"] = json!(75);
    std::fs::write(&path, sample.to_string()).unwrap();
    let doc = config::load_vendor_routing(&path).unwrap();
    assert_eq!(
        doc["compatibility"]["min_max_tokens"],
        json!({"mode":"preserve","enabled":false,"value":128})
    );
    assert_eq!(doc["compatibility"]["home_path_unify"], json!(true));
    assert_eq!(
        config::min_max_tokens(Some(&json!({"mode":"raise"})))["mode"],
        "floor"
    );
    assert_eq!(doc["pool"]["unbound_idle_first_window_seconds"], 75);
    assert!(
        doc["mixed_pool_defaults"]
            .get("unbound_idle_first_window_seconds")
            .is_none()
    );
    let first = std::fs::read(&path).unwrap();
    assert_eq!(doc, config::load_vendor_routing(&path).unwrap());
    assert_eq!(first, std::fs::read(&path).unwrap());
    for (name, strategy, queue, sticky, deadline) in [
        ("anthropic", "cache_first", 17, false, 60000),
        ("openai", "fill", 17, false, 155000),
        ("google", "cache_first", 0, true, 60000),
    ] {
        let policy = &doc["vendors"][name];
        assert_eq!(policy["scheduler"]["strategy"], strategy);
        assert_eq!(policy["scheduler"]["queue_max"], queue);
        assert_eq!(policy["scheduler"]["same_account_retry_max_hop_ms"], 10000);
        assert_eq!(policy["session"]["enabled"], sticky);
        assert_eq!(policy["session"]["session_queue_timeout_ms"], deadline);
        assert_eq!(
            policy["session"]["session_overflow_policy"],
            "wait_then_spill"
        );
        assert_eq!(doc["health_probe"][name]["realtime_probe"], false);
        assert_eq!(
            doc["health_probe"][name]["match"]["max_tokens"].as_f64(),
            Some(20.)
        );
    }
    assert_eq!(
        doc["vendors"]["openai"]["scheduler"]["account_max_concurrency"],
        7
    );
    assert_eq!(
        doc["vendors"]["openai"]["scheduler"]["queue_timeout_ms"],
        3300
    );
    assert_eq!(
        doc["vendors"]["google"]["scheduler"]["attach_native_side_requests"],
        false
    );
    std::fs::remove_file(path).unwrap();
}

fn routing_fixture(name: &str, doc: Value) -> (RoutingRuntime, Arc<TestGateway>) {
    let root = std::env::temp_dir().join(format!("vendor-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("routing.json");
    std::fs::write(&path, doc.to_string()).unwrap();
    let gateway = Arc::new(TestGateway(
        RuntimeViewStore::new(
            RuntimeViewConfig {
                project_root: root,
                routing_file: path.clone(),
                mtime_fallback_interval: std::time::Duration::ZERO,
                enable_watcher: false,
            },
            None,
            None,
        )
        .unwrap(),
    ));
    let rt = RoutingRuntime::load(path, gateway.clone()).unwrap();
    gateway.0.reload_routing_now();
    (rt, gateway)
}

#[tokio::test]
async fn routing_saves_preserve_private_google_config_only_on_disk() {
    let initial = json!({"oauth_client_secret":"synthetic-old", "enabled":true});
    let (rt, gateway) = routing_fixture(
        "google-private",
        json!({"gemini":{"official_forward":initial,"capabilities":["acp_admission_v1"]}}),
    );
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&rt.path).unwrap()).unwrap();
    let put = rt
        .put(json!({"quota":{"exhaustion_guard":true}}))
        .await
        .unwrap();
    let mut disk = read();
    assert_eq!(disk["gemini"]["official_forward"], initial);
    assert_eq!(put["applied"], true);

    // The dedicated Google endpoint updates the file and gateway, not the panel document.
    let updated = json!({"oauth_client_secret":"synthetic-new", "future":{"keep":true}});
    disk["gemini"]["official_forward"] = updated.clone();
    std::fs::write(&rt.path, disk.to_string()).unwrap();
    gateway.0.reload_routing_now();
    let changed = rt
        .put(json!({"gemini":{"default_google_search":false,"official_forward":initial}}))
        .await
        .unwrap();
    assert_eq!(changed["applied"], true);
    assert_eq!(read()["gemini"]["official_forward"], updated);
    let capacity = rt
        .put(json!({
            "capacity_action":"save", "capacity_vendor":"google",
            "capacity_defaults":rt.view().await["data"]["capacity_presets"]["google"]["standard"]
        }))
        .await
        .unwrap();
    assert_eq!(capacity["applied"], true);
    let disk = read();
    assert_eq!(disk["gemini"]["official_forward"], updated);
    assert_eq!(disk["gemini"]["capabilities"], json!(["acp_admission_v1"]));
    assert_eq!(disk["gemini"]["default_google_search"], false);
    let fallback = RoutingRuntime::new(rt.path.clone(), disk, gateway);
    for value in [
        rt.view().await,
        put,
        changed,
        capacity,
        json!(rt.apply_log()),
        config::public_routing_config(&fallback.current()),
    ] {
        assert!(!value.to_string().contains("official_forward"));
        assert!(!value.to_string().contains("synthetic-"));
    }
    std::fs::write(&rt.path, b"{").unwrap();
    assert_eq!(
        rt.put(json!({"quota":{"exhaustion_guard":false}}))
            .await
            .unwrap_err()
            .status,
        503
    );
    assert_eq!(std::fs::read(&rt.path).unwrap(), b"{");
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn omitted_settings_are_projected_in_both_receipts_without_persisting_them() {
    let (rt, _) = routing_fixture("omitted", json!({}));
    let get = rt.view().await;
    let put = rt
        .put(json!({"vendors":{"google":{"scheduler":{"queue_max":5}}}}))
        .await
        .unwrap();
    let file: Value = serde_json::from_slice(&std::fs::read(&rt.path).unwrap()).unwrap();
    for (key, expected) in [
        ("/quota/exhaustion_guard", json!(false)),
        ("/quota/exhaustion_guard_new_session", json!(0.85)),
        ("/quota/exhaustion_guard_stop", json!(0.95)),
        ("/quota/gate_overshoot", json!(0.05)),
        ("/inference/prewarm_enabled", json!(false)),
        ("/codex/quota/daily_session_limit", json!(0)),
        ("/codex/quota/daily_image_limit", json!(0)),
        ("/codex/quota/new_session_ratio", json!(0.0)),
        ("/gemini/default_google_search", json!(true)),
        ("/failover/max_request_mib", json!(32)),
        ("/compatibility/claude_client_policy", json!("off")),
        ("/compatibility/claude_code_only", json!(false)),
        ("/compatibility/detect_proxied_official_cc", json!(true)),
        ("/compatibility/blocked_clients/openclaw", json!(false)),
        ("/compatibility/blocked_clients/t3_code", json!(false)),
        ("/compatibility/client_version_gate/enabled", json!(false)),
        ("/compatibility/client_version_gate/mode", json!("shadow")),
        (
            "/compatibility/client_version_gate/grace_minutes",
            json!(60),
        ),
        (
            "/compatibility/client_version_gate/claude_cli/max_embedded_patch_lag",
            json!(5),
        ),
        (
            "/compatibility/client_version_gate/claude_desktop/embedded_cli_policy",
            json!("lag"),
        ),
        ("/compatibility/official_cc_passthrough", json!(false)),
        ("/compatibility/cc_entrypoint", json!("cli")),
    ] {
        for data in [&get["data"], &put] {
            assert_eq!(data.pointer(key), Some(&expected), "{key}");
        }
        assert!(file.pointer(key).is_none(), "persisted {key}");
    }
    let saved = rt.put(json!({"quota":{"gate_overshoot":0.35,"exhaustion_guard":true,"exhaustion_guard_stop":0.97}})).await.unwrap();
    let policy = vm2_schedcfg::pools::anthropic_quota_policy(&rt.current(), None);
    assert_eq!(policy["quota"]["gate_overshoot"], 0.35);
    assert_eq!(policy["quota"]["exhaustion_guard_stop"], 0.97);
    assert_eq!(saved["quota"]["gate_overshoot"], 0.35);
    let changed = rt
        .put(json!({"gemini":{"default_google_search":false}}))
        .await
        .unwrap();
    assert_eq!(changed["gemini"]["default_google_search"], false);
    assert_eq!(rt.current()["gemini"]["default_google_search"], false);
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn quota_only_save_waiting_for_scheduler_is_not_applied() {
    struct Stale(Arc<RoutingSnapshot>);
    #[async_trait]
    impl RoutingHooks for Stale {
        async fn loaded_routing(&self, _: bool) -> Option<Arc<RoutingSnapshot>> {
            Some(self.0.clone())
        }
    }
    let (mut rt, gateway) = routing_fixture("stale", json!({}));
    rt.put(json!({"quota":{"exhaustion_guard":false}}))
        .await
        .unwrap();
    rt.hooks = Arc::new(Stale(gateway.0.routing()));
    let pending = rt
        .put(json!({"quota":{"exhaustion_guard":true}}))
        .await
        .unwrap();
    assert_eq!(rt.current()["quota"]["exhaustion_guard"], true);
    assert_eq!(pending["applied"], false);
    assert_eq!(rt.view().await["data"]["applied"], false);
    assert_eq!(pending["quota"]["exhaustion_guard"], false);
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn home_path_unify_stale_snapshot_and_omitted_put_receipt_project_live_value() {
    struct Stale(Arc<RoutingSnapshot>);
    #[async_trait]
    impl RoutingHooks for Stale {
        async fn loaded_routing(&self, _: bool) -> Option<Arc<RoutingSnapshot>> {
            Some(self.0.clone())
        }
    }
    let (mut rt, gateway) = routing_fixture("stale-hpu", json!({}));
    assert_eq!(
        rt.view().await["data"]["compatibility"]["home_path_unify"],
        json!(true)
    );
    // Freeze the gateway's live snapshot while home_path_unify is still true.
    rt.hooks = Arc::new(Stale(gateway.0.routing()));
    let pending = rt
        .put(json!({"compatibility":{"home_path_unify":false}}))
        .await
        .unwrap();
    assert_eq!(rt.current()["compatibility"]["home_path_unify"], false);
    assert_eq!(pending["applied"], false);
    assert_eq!(
        pending["compatibility"]["home_path_unify"],
        json!(true),
        "stale PUT receipt must reflect live snapshot value so UI reports mismatch"
    );
    assert_eq!(
        rt.view().await["data"]["compatibility"]["home_path_unify"],
        json!(true),
        "stale GET view must reflect live snapshot value"
    );
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();

    // Unrelated PUT on a runtime whose doc omits compatibility.home_path_unify must still
    // project the effective boolean in the PUT receipt (matching GET) so shallow client cache
    // merges do not wipe the toggle to undefined.
    let root = std::env::temp_dir().join(format!("vendor-omitted-hpu-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let rt_omitted = RoutingRuntime::new(
        root.join("routing.json"),
        json!({}),
        Arc::new(NoRoutingHooks),
    );
    let get = rt_omitted.view().await;
    let put = rt_omitted
        .put(json!({"failover":{"max_request_mib":32}}))
        .await
        .unwrap();
    assert_eq!(
        get["data"].pointer("/compatibility/home_path_unify"),
        Some(&json!(true))
    );
    assert_eq!(
        put.pointer("/compatibility/home_path_unify"),
        Some(&json!(true)),
        "unrelated PUT receipt must project compatibility.home_path_unify"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn legacy_code_only_switch_preserves_explicit_client_policy() {
    let (rt, gateway) = routing_fixture(
        "policy",
        json!({"compatibility":{"claude_client_policy":"claude_code_or_omp"}}),
    );
    let view = rt.view().await;
    assert_eq!(
        view["data"]["compatibility"]["claude_client_policy"],
        "claude_code_or_omp"
    );
    assert_eq!(view["data"]["compatibility"]["claude_code_only"], true);
    // Legacy boolean patch must not silently erase explicit tri-state policy.
    for enabled in [false, true] {
        let result = rt
            .put(json!({"compatibility":{"claude_code_only":enabled}}))
            .await
            .unwrap();
        assert_eq!(
            result["compatibility"]["claude_client_policy"],
            "claude_code_or_omp"
        );
        let loaded = gateway.0.routing();
        assert_eq!(
            loaded.raw.pointer("/compatibility/claude_client_policy"),
            Some(&json!("claude_code_or_omp"))
        );
    }
    // Explicit tri-state updates work for all three modes.
    for (mode, restricts) in [
        ("off", false),
        ("claude_code", true),
        ("claude_code_or_omp", true),
    ] {
        let result = rt
            .put(json!({"compatibility":{"claude_client_policy":mode}}))
            .await
            .unwrap();
        assert_eq!(result["compatibility"]["claude_client_policy"], mode);
        assert_eq!(result["compatibility"]["claude_code_only"], restricts);
        let loaded = gateway.0.routing();
        let policy = vm2_admission::AdmissionRouting::from_routing(&loaded.raw);
        let outcome = vm2_admission::admit_claude_client(
            &vm2_admission::NodeHeaders::new(),
            &json!({}),
            &policy,
            false,
            || vm2_admission::RelayVerdict::Absent,
        );
        assert_eq!(outcome.allowed, !restricts);
    }
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn thinking_display_and_auto_compact_window_trigger_kernel_persona_sync() {
    let (rt, _gateway) = routing_fixture("compat-sync", json!({}));
    for patch in [
        json!({"compatibility":{"thinking_display":"passthrough"}}),
        json!({"compatibility":{"auto_compact_window":500_000}}),
    ] {
        rt.clear_apply_log();
        rt.put(patch).await.unwrap();
        assert!(
            rt.apply_log()
                .iter()
                .any(|entry| entry["subsystem"] == "kernel_persona"),
            "expected kernel_persona sync in {:?}",
            rt.apply_log()
        );
    }
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn max_request_mib_validates_bounds_and_probe_intervals_reject_out_of_range() {
    let (mut rt, _gateway) = routing_fixture("bounds", json!({}));
    rt.max_body_bytes = 64.0 * 1024.0 * 1024.0;
    for bad in [json!(4), json!(129), json!(16.5), json!("32"), json!(null)] {
        let err = rt
            .put(json!({"failover":{"max_request_mib":bad}}))
            .await
            .unwrap_err();
        assert_eq!(err.status, 400, "max_request_mib={bad}");
        assert_eq!(
            err.body["error"]["code"],
            "invalid_failover_max_request_mib"
        );
    }
    let ok = rt
        .put(json!({"failover":{"max_request_mib":96}}))
        .await
        .unwrap();
    // View reflects process ceiling (64 MiB).
    assert_eq!(ok["failover"]["max_request_mib"], json!(64));
    for (vendor, interval, ttl) in [
        ("anthropic", 29, 30),
        ("anthropic", 30, 172_801),
        ("google", 59, 60),
        ("google", 60, 29),
    ] {
        let err = rt
            .put(json!({"health_probe":{(vendor):{"interval_sec":interval,"cache_ttl_sec":ttl}}}))
            .await
            .unwrap_err();
        assert_eq!(err.status, 400, "{vendor} {interval}/{ttl}");
    }
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

/// Tables saved before `sticky_overflow` existed, with and without the vendor policies.
#[tokio::test]
async fn an_older_capacity_table_loads_in_both_file_formats_and_saves_one_vendor() {
    use vm2_core::routing::capacity::STANDARD;
    let template =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config/routing.json");
    let mut older: Value = serde_json::from_slice(&std::fs::read(template).unwrap()).unwrap();
    older.as_object_mut().unwrap().remove("vendors");
    older["pool"]["max_primary_sessions"] = json!(4);
    let mut table = STANDARD.clone();
    let rows = table.as_object_mut().unwrap();
    rows.retain(|key, _| !key.contains("premium"));
    for row in rows.values_mut() {
        row.as_object_mut().unwrap().remove("sticky_overflow");
    }
    rows["anthropic_pro"]["session_slots"] = json!(5);
    rows["openai_plus"]["max_concurrency"] = json!(9);
    rows["gemini_starter"]["max_sessions"] = json!(17);
    older["capacity_defaults"] = table.clone();
    let mut split = older.clone();
    vendors::migrate(&mut split).unwrap();

    for (name, saved) in [("older", older), ("split", split)] {
        let (rt, gateway) = routing_fixture(name, saved);
        let doc = rt.current();
        let loaded = &doc["capacity_defaults"];
        for (key, row) in table.as_object().unwrap() {
            for (field, value) in row.as_object().unwrap() {
                assert_eq!(&loaded[key][field], value, "{name} {key}.{field}");
            }
        }
        for (key, row) in STANDARD.as_object().unwrap() {
            assert_eq!(
                loaded[key]["sticky_overflow"], row["sticky_overflow"],
                "{name} {key}"
            );
        }
        assert_eq!(loaded["anthropic_team_premium"]["session_slots"], 5);
        assert_eq!(loaded["openai_business_premium"]["max_concurrency"], 9);
        for vendor in vendors::NAMES {
            assert_eq!(
                doc["vendors"][vendor]["scheduler"]["max_primary_sessions"],
                4
            );
        }
        let bytes = std::fs::read(&rt.path).unwrap();
        assert_eq!(*doc, config::load_vendor_routing(&rt.path).unwrap());
        assert_eq!(bytes, std::fs::read(&rt.path).unwrap(), "{name}");

        for (vendor, plan, max) in [
            ("anthropic", "anthropic_team_premium", 20),
            ("openai", "openai_pro_ultra", 256),
            ("google", "gemini_teams_premium", 20),
        ] {
            let before = rt.current()["capacity_defaults"].clone();
            let mut next = before.clone();
            for row in next.as_object_mut().unwrap().values_mut() {
                row["sticky_overflow"] = json!(0);
            }
            next[plan]["sticky_overflow"] = json!(max);
            rt.put(
                json!({"capacity_action":"save","capacity_vendor":vendor,"capacity_defaults":next}),
            )
            .await
            .unwrap();
            let live = gateway.0.routing().raw["capacity_defaults"].clone();
            let prefix = vm2_core::routing::capacity::prefix(vendor).unwrap();
            for key in STANDARD.as_object().unwrap().keys() {
                let from = if key.starts_with(prefix) {
                    &next
                } else {
                    &before
                };
                assert_eq!(live[key], from[key], "{name} {vendor} {key}");
            }
            next[plan]["sticky_overflow"] = json!(max + 1);
            assert_eq!(
                rt.put(json!({"capacity_action":"save","capacity_vendor":vendor,"capacity_defaults":next}))
                    .await
                    .unwrap_err()
                    .status,
                400
            );
        }
        std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
    }
}

#[tokio::test]
async fn codex_save_preserves_ws_and_ingress_limits_and_drops_dead_keys() {
    let seed = json!({
        "codex": {
            "official_passthrough": true,
            "convert": {
                "chat_to_codex": true,
                "completions_to_codex": true,
                "anthropic_to_codex": true
            },
            "ws_limits": {
                "warm_target": 30,
                "fallback_after_ms": 650,
                "proxy_retries_per_second": 12
            },
            "ingress_limits": {
                "requests": 256,
                "images": 8
            }
        }
    });
    let (rt, _) = routing_fixture("codex-limits", seed);
    let disk: Value = serde_json::from_slice(&std::fs::read(&rt.path).unwrap()).unwrap();
    assert_eq!(disk["codex"]["ws_limits"]["warm_target"], 0);
    let saved = rt
        .put(json!({ "codex": { "user_agent": "codex_cli_rs/0.180.0 (linux x86_64)" } }))
        .await
        .unwrap();
    assert_eq!(saved["codex"]["ws_limits"]["fallback_after_ms"], 650);
    assert_eq!(saved["codex"]["ws_limits"]["proxy_retries_per_second"], 12);
    assert_eq!(saved["codex"]["ingress_limits"]["requests"], 256);
    assert_eq!(saved["codex"]["ingress_limits"]["images"], 8);
    assert!(saved["codex"].get("official_passthrough").is_none());
    assert!(
        saved["codex"]["convert"]
            .get("anthropic_to_codex")
            .is_none()
    );

    assert_eq!(saved["codex"]["ws_limits"]["warm_target"], 0);
    assert_eq!(
        saved["vendors"]["openai"]["session"]["session_ttl_seconds"],
        3600
    );
    assert_eq!(
        saved["vendors"]["anthropic"]["session"]["session_ttl_seconds"],
        86400
    );
    rt.put(json!({"vendors":{"openai":{"session":{"session_ttl_seconds":7200}}}}))
        .await
        .unwrap();
    let mut rows = rt.view().await["data"]["capacity_defaults"].clone();
    for target in [0, 128, 50] {
        rows["openai_pro"]["ws_warm_target"] = json!(target);
        let saved = rt.put(json!({"capacity_action":"save","capacity_vendor":"openai","capacity_defaults":rows})).await.unwrap();
        assert_eq!(
            saved["capacity_defaults"]["openai_pro"]["ws_warm_target"],
            target
        );
        assert_eq!(
            config::load_vendor_routing(&rt.path).unwrap()["capacity_defaults"],
            rows
        );
    }
    // Partial patch merges within ws_limits without dropping sibling fields.
    let patched = rt
        .put(json!({ "codex": { "ws_limits": { "idle_ttl_ms": 120_000 } } }))
        .await
        .unwrap();
    assert_eq!(patched["codex"]["ws_limits"]["fallback_after_ms"], 650);
    assert_eq!(patched["codex"]["ws_limits"]["idle_ttl_ms"], 120_000);
    assert_eq!(patched["codex"]["ws_limits"]["warm_target"], 0);
    assert_eq!(
        rt.put(json!({"codex":{"ws_limits":{"warm_target":30}}}))
            .await
            .unwrap_err()
            .status,
        400
    );
    assert_eq!(
        patched["vendors"]["openai"]["session"]["session_ttl_seconds"],
        7200
    );
    for invalid in [json!(-1), json!(129), json!(1.5), json!("50"), Value::Null] {
        let bad = json!({"codex":{"ws_limits":{"warm_target":invalid}}});
        assert_eq!(rt.put(bad).await.unwrap_err().status, 400);
        rows["openai_pro"]["ws_warm_target"] = invalid;
        assert_eq!(rt.put(json!({"capacity_action":"save","capacity_vendor":"openai","capacity_defaults":rows})).await.unwrap_err().status,400);
    }

    // Invalid limits and retired quota keys are rejected with 400.
    for bad in [
        json!({ "codex": { "ws_limits": { "unknown_key": 1 } } }),
        json!({ "codex": { "ws_limits": { "fallback_after_ms": -1 } } }),
        json!({ "codex": { "ingress_limits": { "requests": "256" } } }),
        json!({ "codex": { "quota": { "max_concurrency": 5 } } }),
        json!({ "codex": { "quota": { "account_max_concurrency": 5 } } }),
    ] {
        assert_eq!(rt.put(bad.clone()).await.unwrap_err().status, 400, "{bad}");
    }
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn codex_media_switches_save_one_at_a_time_and_reach_the_gateway() {
    use vm2_core::routing::CodexMedia;
    let (rt, gateway) = routing_fixture("codex-media", json!({ "codex": {} }));
    let seen = || {
        let store = &gateway.0;
        let openai = store.routing_for_vendor(store.routing(), "openai");
        CodexMedia::of(&openai.raw["codex"]).to_json()
    };
    let defaults = json!({ "video": true, "sound": false, "live": true });
    assert_eq!(rt.view().await["data"]["codex"]["media"], defaults);
    assert_eq!(seen(), defaults);

    // Each save sends one switch and must leave the others alone.
    for (patch, want) in [
        (
            json!({ "video": false }),
            json!({ "video": false, "sound": false, "live": true }),
        ),
        (
            json!({ "sound": true }),
            json!({ "video": false, "sound": true, "live": true }),
        ),
        (
            json!({ "live": false }),
            json!({ "video": false, "sound": true, "live": false }),
        ),
        (
            json!({ "video": true }),
            json!({ "video": true, "sound": true, "live": false }),
        ),
    ] {
        let saved = rt
            .put(json!({ "codex": { "media": patch } }))
            .await
            .unwrap();
        assert_eq!(saved["codex"]["media"], want);
        assert_eq!(rt.view().await["data"]["codex"]["media"], want);
        assert_eq!(seen(), want);
    }
    for bad in [
        json!(true),
        json!({ "video": "off" }),
        json!({ "music": true }),
    ] {
        let err = rt.put(json!({ "codex": { "media": bad } })).await;
        assert_eq!(err.unwrap_err().status, 400);
    }
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn codex_key_isolation_is_off_by_default_and_reaches_the_gateway_when_saved() {
    let (rt, gateway) = routing_fixture("codex-key-isolation", json!({}));
    let before = rt.current();
    assert_eq!(
        rt.view().await["data"]["codex"]["session_isolation_by_key"],
        false
    );

    let saved = rt
        .put(json!({"codex": {"session_isolation_by_key": true}}))
        .await
        .unwrap();
    assert_eq!(saved["codex"]["session_isolation_by_key"], true);
    assert_eq!(
        rt.view().await["data"]["codex"]["session_isolation_by_key"],
        true
    );
    assert_eq!(
        gateway.0.routing().raw["codex"]["session_isolation_by_key"],
        true
    );
    for vendor in ["anthropic", "google"] {
        assert_eq!(
            rt.current()["vendors"][vendor],
            before["vendors"][vendor],
            "{vendor}"
        );
    }

    // Saving another codex setting keeps the switch.
    let kept = rt
        .put(json!({"codex": {"user_agent": "auto"}}))
        .await
        .unwrap();
    assert_eq!(kept["codex"]["session_isolation_by_key"], true);

    let err = rt
        .put(json!({"codex": {"session_isolation_by_key": "true"}}))
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn codex_workspace_privacy_is_off_by_default_and_saves_for_openai_only() {
    let (rt, _) = routing_fixture("codex-workspace-privacy", json!({}));
    let before = rt.view().await["data"].clone();
    assert_eq!(before["codex"]["workspace_privacy"]["enabled"], false);

    let saved = rt
        .put(json!({ "codex": { "workspace_privacy": { "enabled": true } } }))
        .await
        .unwrap();
    let reloaded = rt.view().await["data"].clone();
    let disk: Value = serde_json::from_slice(&std::fs::read(&rt.path).unwrap()).unwrap();
    for doc in [&saved, &reloaded, &disk] {
        assert_eq!(doc["codex"]["workspace_privacy"]["enabled"], true);
    }
    // Nothing else moves: not the other vendors, not OpenAI's own redaction or analytics.
    for field in ["vendors", "gemini", "anthropic", "redaction"] {
        assert_eq!(reloaded[field], before[field], "{field}");
    }
    let mut codex = before["codex"].clone();
    codex["workspace_privacy"]["enabled"] = json!(true);
    assert_eq!(reloaded["codex"], codex);

    for bad in [json!(true), json!({ "enabled": "yes" })] {
        let patch = json!({ "codex": { "workspace_privacy": bad } });
        assert_eq!(rt.put(patch).await.unwrap_err().status, 400);
    }
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn codex_media_prices_save_one_at_a_time_and_reach_only_the_openai_gateway() {
    use vm2_core::routing::CodexMediaPrices;
    let (rt, gateway) = routing_fixture("codex-media-prices", json!({ "codex": {} }));
    let seen = |vendor: &str| {
        let store = &gateway.0;
        let routing = store.routing_for_vendor(store.routing(), vendor);
        CodexMediaPrices::of(&routing.raw["codex"]).to_json()
    };
    let mut want =
        json!({ "video_view": 0, "live_call": 0, "sound_generate": 0, "sound_extend": 0 });
    assert_eq!(rt.view().await["data"]["codex"]["media_prices"], want);

    for (key, price) in [
        ("video_view", json!(0.02)),
        ("live_call", json!(1)),
        ("sound_generate", json!(0.000001)),
        ("video_view", json!(0)),
    ] {
        want[key] = price.clone();
        let mut patch = json!({});
        patch[key] = price;
        let saved = rt
            .put(json!({ "codex": { "media_prices": patch } }))
            .await
            .unwrap();
        assert_eq!(saved["codex"]["media_prices"], want);
        // The switches next to it are untouched.
        assert_eq!(saved["codex"]["media"]["video"], true);
        assert_eq!(rt.view().await["data"]["codex"]["media_prices"], want);
        assert_eq!(seen("openai"), want);
    }
    for bad in [
        json!(1),
        json!({ "video_view": -0.01 }),
        json!({ "video_view": "0.02" }),
        json!({ "video_view": null }),
        json!({ "music": 1 }),
    ] {
        let err = rt.put(json!({ "codex": { "media_prices": bad } })).await;
        assert_eq!(err.unwrap_err().status, 400);
    }
    assert_eq!(seen("openai"), want);
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn protective_switches_are_off_until_turned_on_and_reach_the_live_gateway() {
    let (rt, gateway) = routing_fixture("protective-switches", json!({}));
    let switches = [
        ("failover", "account_auto_stop"),
        ("failover", "refusal_account_cooldown"),
        ("concurrency", "small_pool_key_cap"),
    ];
    let shown = rt.view().await["data"].clone();
    for (block, field) in switches {
        assert_eq!(shown[block][field], false, "{block}.{field}");
        assert_ne!(gateway.0.routing().raw[block][field], true);
    }
    for on in [true, false] {
        for (block, field) in switches {
            let saved = rt.put(json!({ (block): { (field): on } })).await.unwrap();
            assert_eq!(saved[block][field], on, "{block}.{field}");
            assert_eq!(gateway.0.routing().raw[block][field], on);
            for vendor in vendors::NAMES {
                let store = &gateway.0;
                let routing = store.routing_for_vendor(store.routing(), vendor);
                assert_eq!(routing.raw[block][field], on, "{vendor} {block}.{field}");
            }
        }
    }
    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn client_version_gate_validates_deep_merges_and_notifies_hook() {
    let (rt, _gateway) = routing_fixture("client-version-gate", json!({}));
    let saved = rt
        .put(json!({
            "compatibility": {
                "client_version_gate": {
                    "enabled": true,
                    "mode": "enforce",
                    "grace_minutes": 45,
                    "claude_cli": { "min_version": "2.1.350", "max_embedded_patch_lag": 3 }
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(
        saved["compatibility"]["client_version_gate"]["enabled"],
        true
    );
    assert_eq!(
        saved["compatibility"]["client_version_gate"]["mode"],
        "enforce"
    );
    assert_eq!(
        saved["compatibility"]["client_version_gate"]["claude_cli"]["min_version"],
        "2.1.350"
    );

    // Partial patch preserves untouched sibling fields inside claude_cli.
    let patched = rt
        .put(json!({
            "compatibility": {
                "client_version_gate": {
                    "claude_cli": { "max_embedded_patch_lag": 8 }
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(
        patched["compatibility"]["client_version_gate"]["mode"],
        "enforce"
    );
    assert_eq!(
        patched["compatibility"]["client_version_gate"]["claude_cli"]["min_version"],
        "2.1.350"
    );
    assert_eq!(
        patched["compatibility"]["client_version_gate"]["claude_cli"]["max_embedded_patch_lag"],
        8
    );

    assert!(
        rt.apply_log()
            .iter()
            .any(|row| row["subsystem"] == "client_version_gate"),
        "expected hot_apply to record client_version_gate hook"
    );

    // Invalid mode or semver is rejected with 400.
    let err = rt
        .put(json!({
            "compatibility": {
                "client_version_gate": { "mode": "bogus", "claude_cli": { "min_version": "nope" } }
            }
        }))
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);

    std::fs::remove_dir_all(rt.path.parent().unwrap()).unwrap();
}
