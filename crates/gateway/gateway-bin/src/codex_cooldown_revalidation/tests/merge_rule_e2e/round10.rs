use super::*;
use gateway_upstream::lease_guard::LeaseGuard;

async fn acquire(engine: &Arc<SchedulerEngine>) -> LeaseGuard {
    let request = serde_json::from_value(json!({
        "request_id":"fake-request", "origin_pool_id":"__virtual_codex__",
        "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
        "model":"gpt-5", "session_id":"fake-session", "skip_session_gate":true
    }))
    .unwrap();
    let lease = engine.acquire(request).await.unwrap();
    LeaseGuard::with_node(engine.clone(), lease.lease_id, lease.selected_node.node_key)
}

fn opening() -> http::HeaderMap {
    header_map(&[
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-used-percent", "30"),
    ])
}

async fn release_after_frame(switch: bool) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await;
    let vm = codex_vm_with_account("fake-a");
    let (engine, clock) = boot_standby(&vm, None, CLOCK_T0);
    let mut guard = acquire(&engine).await;
    guard.set_frame_quota(Some(Arc::default()));
    let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let qh = FailoverRunner::apply_codex_response_on(
        &engine,
        Some(&crate::wiring::build_codex_runtime_persist_hook(tx)),
        NODE_KEY.into(),
        ("vm-test", &grant),
        http::StatusCode::OK,
        &opening(),
        None,
    );
    let mut row = None;
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    assert_eq!(windows(&engine).0, 30.0);
    let vm = if switch {
        codex_vm_with_account("fake-b")
    } else {
        vm
    };
    clock.set(CLOCK_T0 + 1);
    let writer = if switch {
        boot_standby(&vm, None, CLOCK_T0).0
    } else {
        engine.clone()
    };
    let saved = write_five(&writer, pg.as_ref(), &mut row, 100).await;
    if switch {
        switch_slot(&engine, &vm, &saved);
    }
    assert!(gate_reached(&engine));
    guard.commit();
    assert!(guard.release_ok(None, None, qh).released);
    assert_eq!(windows(&engine).0, 100.0);
    assert!(gate_reached(&engine));
    assert_eq!(
        round5::panel_windows(&engine, &vm, Some(&saved), CLOCK_T0 + 1).0,
        Some(100.0)
    );
    assert!(gate_reached(
        &boot_standby(&vm, Some(&saved), CLOCK_T0 + 1).0
    ));
}

#[tokio::test]
async fn obs_release() {
    release_after_frame(false).await;
}

#[tokio::test]
async fn obs_release_switch() {
    release_after_frame(true).await;
}
