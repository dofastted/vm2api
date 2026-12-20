use super::*;
use round10::{replace, reset_fixture, rotate, versioned};
use vm2_schedcfg::codex::quota_grant;

async fn can_acquire(engine: &SchedulerEngine) -> bool {
    let request = serde_json::from_value(json!({
        "request_id":"fake-check", "origin_pool_id":"__virtual_codex__",
        "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
        "model":"gpt-5", "session_id":"fake-check", "skip_session_gate":true
    }))
    .unwrap();
    engine.acquire(request).await.is_ok()
}

fn threshold(engine: &SchedulerEngine) {
    let snapshot = engine.config_snapshot();
    let mut config_snapshot = snapshot.raw.clone();
    config_snapshot.codex_quota.limit_5h = 0.95;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: snapshot.config_version() + 1,
                config_snapshot,
            })
            .applied
    );
}

#[derive(Clone, Copy, Debug)]
pub(super) enum BindAt {
    BeforeSecondStream,
    BeforeSecondEnqueue,
    AfterBoth,
}

pub(super) async fn pending(pg: &vm2_store::Store, at: BindAt, pct: u32, explicit: bool) {
    use crate::cp_routes::codex_cred_runtime::tests::{late_grant_fixture, refresh_identity};
    use crate::wiring::quota_pg_tests::{enqueue, flush_pending};
    let t = CLOCK_T0;
    reset_fixture(pg).await;
    let (dir, rt) = late_grant_fixture().await;
    let x = versioned("", 1);
    replace(pg, &x).await;
    let (engine, clock) = boot_standby(&x, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut pending = std::collections::HashMap::new();
    stream_frame(
        &mut stream_tap(&engine, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":pct}}),
    );
    enqueue(&engine, &mut pending, rx.try_recv().unwrap());
    assert_eq!(pending["vm-test"].grant, quota_grant(&x));
    let weekly = || {
        stream_frame(
            &mut stream_tap(&engine, &tx),
            json!({"secondary":{"window_minutes":10080,"used_percent":40}}),
        )
    };
    if !matches!(at, BindAt::BeforeSecondStream) {
        weekly();
    }
    if matches!(at, BindAt::AfterBoth) {
        enqueue(&engine, &mut pending, rx.try_recv().unwrap());
        assert_eq!(pending["vm-test"].grant, quota_grant(&x));
    }
    let a = refresh_identity(&rt, "vm-test", &x, "fake-a")
        .await
        .unwrap();
    clock.set(t + 1);
    rotate(&engine, &a, None, t + 1);
    if explicit {
        threshold(&engine);
    }
    if matches!(at, BindAt::BeforeSecondStream) {
        weekly();
    }
    if !matches!(at, BindAt::AfterBoth) {
        let second = rx.try_recv().unwrap();
        assert_eq!(second.used_5h_pct, None);
        enqueue(&engine, &mut pending, second);
    }
    let held = pending["vm-test"].used_5h_pct;
    flush_pending(&engine, Some(pg), &mut None, pending).await;
    let row = committed(Some(pg), &mut None).await;
    control_plane_tick(&engine, &a, Some(&row));
    let disk = read_vm(&dir, "vm-test");
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(disk, a);
    let cold = boot_standby(&disk, Some(&row), t + 3).0;
    if explicit {
        threshold(&cold);
    }
    reset_fixture(pg).await;
    let expected = (pct as f32, 40.);
    assert_eq!(
        (held, windows(&engine), windows(&cold)),
        (Some(f64::from(pct)), expected, expected),
        "{at:?}"
    );
    assert_eq!(
        row["extra"]["codex_quota_account"],
        quota_grant(&a).account_key.as_str()
    );
    assert!(!can_acquire(&engine).await && !can_acquire(&cold).await);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_pending() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 3).await.unwrap();
    for pct in [99, 100] {
        for at in [
            BindAt::BeforeSecondStream,
            BindAt::BeforeSecondEnqueue,
            BindAt::AfterBoth,
        ] {
            pending(&pg, at, pct, true).await;
        }
    }
    pending(&pg, BindAt::BeforeSecondStream, 100, false).await;
}
