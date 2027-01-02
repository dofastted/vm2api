use super::*;
use crate::seed::{SeedCtx, WriteOpts, write_slot_seed_files};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::util::FixedClock;

#[test]
fn telemetry_upload_log_accepts_native_cc_and_crag_sources_and_drops_invalid() {
    let raw = json!([
        {
            "at": "2026-12-16T10:00:00.000Z",
            "ok": true,
            "events": 14,
            "error": null,
            "source": "native_cc"
        },
        {
            "at": "2026-12-16T10:01:00.000Z",
            "ok": true,
            "events": 3,
            "error": null,
            "source": "crag"
        },
        {
            "at": "2026-12-16T10:02:00.000Z",
            "ok": false,
            "events": 0,
            "error": "network_timeout",
            "source": "INVALID_UPPER"
        },
        {
            "at": "2026-12-16T10:03:00.000Z",
            "ok": true,
            "events": 5,
            "error": null
        },
        {
            "at": "2026-12-16T10:04:00.000Z",
            "ok": true,
            "events": 2,
            "error": null,
            "source": "unknown"
        }
    ]);
    let entries = sanitize_crag_telemetry_log_entries(Some(&raw));
    assert_eq!(entries.len(), 5);
    let e0: Value = serde_json::from_str(&entries[0]).unwrap();
    let e1: Value = serde_json::from_str(&entries[1]).unwrap();
    let e2: Value = serde_json::from_str(&entries[2]).unwrap();
    let e3: Value = serde_json::from_str(&entries[3]).unwrap();
    let e4: Value = serde_json::from_str(&entries[4]).unwrap();
    assert_eq!(e0["source"], "native_cc");
    assert_eq!(e0["events"], 14);
    assert_eq!(e1["source"], "crag");
    assert_eq!(e1["events"], 3);
    assert!(
        e2.get("source").is_none(),
        "invalid uppercase source must be dropped rather than forwarded"
    );
    assert!(
        e3.get("source").is_none(),
        "missing source must stay omitted cleanly"
    );
    assert_eq!(e3["events"], 5);
    assert!(
        e4.get("source").is_none(),
        "unknown source outside native_cc|crag must be dropped"
    );
    assert_eq!(e4["events"], 2);
}

#[test]
fn native_tui_telemetry_omits_600s_batch_override_and_preserves_legacy_crag() {
    let routing = json!({ "telemetry": { "upload_interval_seconds": 600 } });

    let vm_native_tui = json!({
        "id": "vm-tui-1",
        "proxy": { "id": "px-1" },
        "capabilities": null,
        "worker_status": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
    });
    assert!(vm_supports_crag_native_tui_telemetry(&vm_native_tui));
    let cfg_tui = build_native_telemetry(&vm_native_tui, None, None, Some(&routing));
    assert!(
        cfg_tui.get("upload_interval_seconds").is_none(),
        "crag_native_tui_telemetry_v1 must not force 600s batching override: {cfg_tui}"
    );
    assert_eq!(cfg_tui["proxy_id"], "px-1");

    let vm_runtime_fallback = json!({
        "id": "vm-tui-rt",
        "capabilities": [],
        "worker_status": { "capabilities": "not-an-array" },
        "runtime": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
    });
    assert!(vm_supports_crag_native_tui_telemetry(&vm_runtime_fallback));

    let vm_newer_manifest = json!({
        "id": "vm-manifest-override",
        "manifest": { "capabilities": ["prompt_spec_v1"] },
        "worker_status": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
    });
    assert!(
        !vm_supports_crag_native_tui_telemetry(&vm_newer_manifest),
        "authoritative manifest must not be overridden by stale persisted capabilities"
    );

    let vm_non_crag = json!({
        "id": "vm-wrap-stale",
        "dataplane": "wrap",
        "worker_status": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
    });
    assert!(!vm_supports_crag_native_tui_telemetry(&vm_non_crag));
    let health_tui = json!({
        "ok": true,
        "runtime_variant": "crag-v2",
        "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1]
    });
    assert!(
        !resolve_apply_crag_native_tui(false, false, Some(&health_tui), &vm_native_tui),
        "non-CRAG VM must never resolve supports_native_tui=true even with stale caps"
    );
    assert!(
        resolve_apply_crag_native_tui(true, false, None, &vm_native_tui),
        "CRAG VM with fresh record capability resolves supports_native_tui=true"
    );

    let vm_legacy = json!({
        "id": "vm-legacy-1",
        "proxy": { "id": "px-2" },
        "worker_status": { "capabilities": ["prompt_spec_v1"] }
    });
    assert!(!vm_supports_crag_native_tui_telemetry(&vm_legacy));
    let cfg_legacy = build_native_telemetry(&vm_legacy, None, None, Some(&routing));
    assert_eq!(cfg_legacy["upload_interval_seconds"], 600);
    assert_eq!(cfg_legacy["proxy_id"], "px-2");

    assert!(supports_crag_native_tui_telemetry(&health_tui));
    let health_legacy = json!({
        "ok": true,
        "runtime_variant": "crag-v2",
        "capabilities": ["prompt_spec_v1"]
    });
    assert!(!supports_crag_native_tui_telemetry(&health_legacy));
}

fn strict_kernel(sent: Arc<std::sync::Mutex<Vec<Value>>>) -> TelemetryApplyFn {
    Arc::new(move |_root, _vm, req, _timeout| {
        sent.lock().unwrap().push(req.clone());
        Box::pin(async move {
            match req.as_object().filter(|o| o.len() == 1) {
                Some(o) if o.get("enabled").is_some_and(Value::is_boolean) => (
                    200,
                    json!({
                        "ok": true,
                        "applied": true,
                        "enabled": o["enabled"],
                        "scope": "native_tui",
                        "upload_confirmed": o["enabled"],
                    }),
                ),
                _ => (
                    400,
                    json!({ "error": {
                        "type": "invalid_request_error",
                        "message": "expected only a boolean enabled field",
                    }}),
                ),
            }
        })
    })
}

#[tokio::test]
async fn running_crag_kernel_accepts_the_published_telemetry_policy() {
    let current = json!({ "ok": true, "crag_native_tui_telemetry_v1": true });
    let old = json!({ "ok": true });
    for slot in [
        GuestIdentity::NotUsed,
        GuestIdentity::PushedKernel,
        GuestIdentity::SharedStoreKernel,
    ] {
        for health in [Some(&current), Some(&old), None] {
            for enabled in [true, false] {
                let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
                let kernel = strict_kernel(sent.clone());
                let res = apply_live_crag_policy(
                    Path::new("/tmp"),
                    &json!({ "id": "vm-strict-1" }),
                    enabled,
                    slot,
                    health,
                    2000,
                    Some(&kernel),
                )
                .await;
                assert_eq!(res["ok"], true, "{res}");
                if enabled && slot != GuestIdentity::NotUsed && health != Some(&current) {
                    assert_eq!(res["applied"], false, "{res}");
                    assert!(sent.lock().unwrap().is_empty());
                } else {
                    assert_eq!(res["applied"], true, "{res}");
                    assert_eq!(*sent.lock().unwrap(), vec![json!({ "enabled": enabled })]);
                }
            }
        }
    }
}

#[tokio::test]
async fn verify_crag_telemetry_policy_accepts_companion_pty_native_tui_scopes() {
    let vm = json!({ "id": "vm-pty-1" });
    for scope in [
        "native_tui",
        "native_cc",
        "companion_pty",
        "headless_bridge",
        "shm_inmem",
    ] {
        let scope_owned = scope.to_owned();
        let mock_apply: TelemetryApplyFn = Arc::new(move |_root, _vm, req, _timeout| {
            let s = scope_owned.clone();
            Box::pin(async move {
                (
                    200,
                    json!({
                        "ok": true,
                        "applied": true,
                        "enabled": req["enabled"],
                        "scope": s,
                        "backend": s,
                        "companion_pid": Value::Null,
                        "upload_confirmed": req["enabled"],
                    }),
                )
            })
        });
        let res =
            verify_crag_telemetry_policy(Path::new("/tmp"), &vm, true, 2000, Some(&mock_apply))
                .await;
        assert_eq!(res["ok"], true, "scope {scope} should succeed: {res}");
        assert_eq!(res["scope"], scope);
        assert_eq!(res["upload_confirmed"], true);
    }
}

#[tokio::test]
async fn shm_inmem_telemetry_capability_omits_600s_override_and_handles_null_companion_pid() {
    let routing = json!({ "telemetry": { "upload_interval_seconds": 600 } });

    let vm_shm = json!({
        "id": "vm-shm-1",
        "proxy": { "id": "px-shm" },
        "capabilities": null,
        "worker_status": { "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1] }
    });
    assert!(vm_supports_crag_native_tui_telemetry(&vm_shm));
    let cfg_shm = build_native_telemetry(&vm_shm, None, None, Some(&routing));
    assert!(
        cfg_shm.get("upload_interval_seconds").is_none(),
        "crag_shm_inmem_telemetry_v1 must omit 600s batching override: {cfg_shm}"
    );
    assert_eq!(cfg_shm["proxy_id"], "px-shm");

    let vm_shm_flag = json!({
        "id": "vm-shm-flag",
        "worker_status": { "crag_shm_inmem_telemetry_v1": true }
    });
    assert!(vm_supports_crag_native_tui_telemetry(&vm_shm_flag));

    let vm_manifest_override = json!({
        "id": "vm-shm-manifest-override",
        "manifest": { "capabilities": ["prompt_spec_v1"] },
        "worker_status": { "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1] }
    });
    assert!(!vm_supports_crag_native_tui_telemetry(
        &vm_manifest_override
    ));

    let vm_non_crag = json!({
        "id": "vm-wrap-shm",
        "dataplane": "wrap",
        "worker_status": { "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1] }
    });
    assert!(!vm_supports_crag_native_tui_telemetry(&vm_non_crag));

    let health_caps = json!({
        "ok": true,
        "runtime_variant": "crag-v2",
        "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1],
        "companion_pid": Value::Null,
    });
    let health_flag = json!({
        "ok": true,
        "runtime_variant": "crag-v2",
        "crag_shm_inmem_telemetry_v1": true,
        "companion_pid": Value::Null,
    });
    assert!(supports_crag_native_tui_telemetry(&health_caps));
    assert!(supports_crag_native_tui_telemetry(&health_flag));
    assert!(resolve_apply_crag_native_tui(
        true,
        true,
        Some(&health_caps),
        &json!({ "id": "vm-shm-1" })
    ));
    assert!(!resolve_apply_crag_native_tui(
        false,
        false,
        Some(&health_caps),
        &vm_shm
    ));

    for health in [&health_caps, &health_flag] {
        for slot in [
            GuestIdentity::NotUsed,
            GuestIdentity::PushedKernel,
            GuestIdentity::SharedStoreKernel,
        ] {
            let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sent_cb = Arc::clone(&sent);
            let kernel: TelemetryApplyFn = Arc::new(move |_root, _vm, req, _timeout| {
                sent_cb.lock().unwrap().push(req.clone());
                Box::pin(async move {
                    (
                        200,
                        json!({
                            "ok": true,
                            "applied": true,
                            "enabled": req["enabled"],
                            "scope": "shm_inmem",
                            "backend": "shm_inmem",
                            "companion_pid": Value::Null,
                            "upload_confirmed": req["enabled"],
                        }),
                    )
                })
            });
            let res = apply_live_crag_policy(
                Path::new("/tmp"),
                &json!({ "id": "vm-shm-live" }),
                true,
                slot,
                Some(health),
                2000,
                Some(&kernel),
            )
            .await;
            assert_eq!(res["ok"], true, "{res}");
            assert_eq!(res["applied"], true, "{res}");
            assert_eq!(res["scope"], "shm_inmem", "{res}");
            assert_eq!(*sent.lock().unwrap(), vec![json!({ "enabled": true })]);
        }
    }

    let status = sanitize_crag_telemetry_status(Some(&json!({
        "enabled": true,
        "opted_out": false,
        "upload_confirmed": true,
        "backend": "shm_inmem",
        "scope": "shm_inmem",
        "companion_pid": Value::Null,
        "pending_events": 0,
        "sent_events_total": 7,
        "failed_batches_total": 0,
        "last_upload_at": "2026-12-26T09:10:00Z",
    })))
    .expect("shm_inmem status with companion_pid: null must sanitize cleanly");
    assert_eq!(status["enabled"], true);
    assert_eq!(status["upload_confirmed"], true);
    assert_eq!(status["sent_events_total"], 7);
}

#[test]
fn seed_panel_telemetry_enable_disable_switch_semantics_preserved() {
    let tmp = std::env::temp_dir().join(format!("vm2-stage3-seed-tel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let root_str = tmp.to_string_lossy().to_string();
    let env = SlotEnv::default();
    let clock = FixedClock(1_770_000_000_000);
    let ctx = SeedCtx {
        project_root: &root_str,
        env: &env,
        clock: &clock,
    };

    let mut pol_on = JsObject::new();
    pol_on.set("telemetry_disabled", false);
    let vm_on = JsObject::new()
        .with("id", "vm-seed-on")
        .with("seed_policy", JsValue::Object(pol_on));
    let res_on = write_slot_seed_files(
        &ctx,
        &vm_on,
        None,
        &WriteOpts {
            existing_settings: Some(JsValue::Object(JsObject::new())),
            replace_env: true,
            crag_native_telemetry: true,
            routing: Some(JsValue::Object(JsObject::new())),
            disable_nonessential_traffic: Some(false),
        },
    )
    .unwrap();
    let env_on = res_on
        .get("settings")
        .and_then(|s| s.get("env"))
        .and_then(JsValue::as_object)
        .unwrap();
    assert!(
        env_on
            .get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
            .is_none()
    );
    assert!(env_on.get("CLAUDE_CODE_DISABLE_TELEMETRY").is_none());

    let mut pol_off = JsObject::new();
    pol_off.set("telemetry_disabled", true);
    let vm_off = JsObject::new()
        .with("id", "vm-seed-off")
        .with("seed_policy", JsValue::Object(pol_off));
    let res_off = write_slot_seed_files(
        &ctx,
        &vm_off,
        None,
        &WriteOpts {
            existing_settings: Some(JsValue::Object(JsObject::new())),
            replace_env: true,
            crag_native_telemetry: true,
            routing: Some(JsValue::Object(JsObject::new())),
            disable_nonessential_traffic: Some(false),
        },
    )
    .unwrap();
    let env_off = res_off
        .get("settings")
        .and_then(|s| s.get("env"))
        .and_then(JsValue::as_object)
        .unwrap();
    assert_eq!(
        env_off.get("CLAUDE_CODE_DISABLE_TELEMETRY"),
        Some(&JsValue::from("1"))
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
