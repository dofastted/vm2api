//! Each seed shuffles enabled steps, including while a lease and another engine's
//! batch are outstanding. The reference owns only the last value per window and
//! generation. It never calls the production merge, timestamp or gating rules.
use super::*;
use crate::cp_routes::codex_cred_runtime::{
    GatewaySlotCredRuntime,
    tests::{late_grant_fixture, late_grant_on},
};
use gateway_upstream::CodexRuntimePersistEvent;
use round10::{acquire, opening, versioned};

const ID: &str = "fake-model";
const KEY: &str = "codex_vm:fake-model";

#[derive(Default)]
struct Expected {
    used: [Option<u32>; 2],
    reset: Option<u64>,
}

impl Expected {
    fn check(&self, engine: &SchedulerEngine, vm: &Value, row: Option<&Value>, at: u64) {
        let expected = self.used.map(|pct| pct.map(f64::from));
        let gated = self.used.into_iter().flatten().any(|pct| pct >= 95);
        for instance in [engine, &boot_standby(vm, row, at).0] {
            let node = instance
                .live_snapshot()
                .nodes
                .into_iter()
                .find(|n| n.node_key == KEY)
                .unwrap();
            assert_eq!(
                node.restrict_reasons
                    .contains(&scheduler_proto::RestrictReason::QuotaGateReached),
                gated
            );
            assert_eq!(
                [node.quota_util_5h_pct, node.quota_util_7d_pct],
                self.used.map(|pct| pct.unwrap_or(0) as f32)
            );
            assert!(!node.permanent_unschedulable);
        }
        let mut panel = vm2_schedcfg::codex::merge_codex_runtime_into_vm(vm, row, at as f64);
        let samples = engine.codex_panel_samples(KEY, &vm2_schedcfg::codex::quota_grant(vm));
        crate::cp_wire::panel::apply_codex_samples(&mut panel, samples, at as f64);
        for (i, name) in ["5h", "7d"].into_iter().enumerate() {
            let pct = panel["codex"]["usage"]["windows"]
                .as_array()
                .and_then(|ws| ws.iter().find(|w| w["id"] == name))
                .and_then(|w| w["used_percent"].as_f64());
            assert_eq!(pct, expected[i], "panel {name}");
            assert_eq!(
                row.and_then(|r| r[format!("used_{name}_pct")].as_f64()),
                expected[i],
                "row {name}"
            );
        }
        if let Some(r) = row {
            assert_eq!(
                r["extra"]["codex_grant_version"],
                vm["codex"]["_token_version"]
            );
            assert_eq!(
                r["reset_5h_at"]
                    .as_str()
                    .and_then(vm2_store::jscompat_local::parse_date_ms),
                self.reset.map(|v| v as i64)
            );
        }
    }
}

#[derive(Debug, Copy, Clone)]
enum Action {
    Header,
    Full,
    Release,
    Relative,
    Secondary,
    Hold,
    Replace,
    FlushOld,
    Image,
    Ordinary,
    Race,
    Clock,
    Promotion,
    Recovery,
    Terminal,
    Revoked,
    Import,
    Refresh,
    Sample(u32),
}
use Action::*;

fn next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state >> 32
}

async fn generated(
    seed: u64,
    at: &mut u64,
    db: Option<&vm2_store::Store>,
    creds: (&std::path::Path, &GatewaySlotCredRuntime),
) {
    let mut rng = seed;
    let (root, _store) = temp_vm_store("fake-model");
    let initial = if seed.is_multiple_of(3) { "" } else { "fake-b" };
    let mut vm = versioned(initial, seed * 16 + 1);
    vm["id"] = json!(ID);
    write_vm(&root, &vm);
    let (engine, clock) = boot_standby(&vm, None, *at);
    let mut expected = Expected::default();
    let mut row = None;
    let mut selected = vm2_schedcfg::codex::quota_grant(&vm);
    if let Some(pg) = db {
        let _ = pg
            .codex_slot_runtime()
            .replace_grant(ID, &selected)
            .await
            .unwrap()
            .into_parts();
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let hook = crate::wiring::build_codex_runtime_persist_hook(engine.clone(), tx);
    let tap = |owner: &Arc<SchedulerEngine>, hook, grant| {
        FailoverRunner::codex_rate_limit_tap_on(owner.clone(), Some(hook), KEY.into(), ID, grant).0
    };
    let mut stream = tap(&engine, hook.clone(), selected.clone());
    let mut lease = None;
    let mut pending: Option<(Arc<SchedulerEngine>, Vec<CodexRuntimePersistEvent>)> = None;
    let mut step = 0;
    // Each list is a causal chain. Lists can be suspended at any edge. A lease
    // remains valid for settlement across replacements, its readings do not.
    let mut chains = vec![
        vec![Header, Full, Release],
        vec![Secondary],
        vec![Relative],
        vec![Hold, Replace, FlushOld, Full, Image, Ordinary],
        vec![Race],
        vec![Clock],
        vec![Promotion],
        vec![Recovery],
        vec![Terminal],
        vec![Revoked],
        vec![Import],
        vec![Refresh],
    ];
    for _ in 0..6 {
        chains.push(vec![Sample((next(&mut rng) % 94) as u32)]);
    }
    while !chains.is_empty() {
        let index = next(&mut rng) as usize % chains.len();
        let op = chains[index].remove(0);
        if chains[index].is_empty() {
            chains.swap_remove(index);
        }
        step += 1;
        *at += 1000 + next(&mut rng) % 500;
        let t = *at;
        clock.set(t);
        eprintln!("model seed={seed} step={step} t={t} op={op:?}");
        match op {
            Header => {
                let grant = vm2_schedcfg::codex::quota_grant(&vm);
                let qh = FailoverRunner::apply_codex_response_on(
                    &engine,
                    Some(&hook),
                    KEY.into(),
                    (ID, &grant),
                    http::StatusCode::OK,
                    &opening(),
                    None,
                );
                expected.used[0] = Some(30);
                lease = Some((acquire(&engine).await, qh));
            }
            Release => {
                let (guard, qh) = lease.take().unwrap();
                guard.commit();
                assert!(guard.release_ok(None, None, qh).released);
            }
            Full | Sample(_) => {
                let pct = if let Sample(p) = op { p } else { 100 };
                stream_frame(
                    &mut stream,
                    json!({"primary":{"window_minutes":300,"used_percent":pct}}),
                );
                expected.used[0] = Some(pct);
            }
            Secondary | Relative => {
                let reset = t / 1000 + 120;
                stream_frame(
                    &mut stream,
                    json!({"primary":{"window_minutes":300,"used_percent":100,"reset_at":reset}}),
                );
                flush_test_frames(&engine, db, &mut row, drain(&mut rx)).await;
                *at += 1;
                clock.set(*at);
                expected.used[0] = Some(100);
                if matches!(op, Secondary) {
                    stream_frame(&mut stream, json!({"secondary":{"used_percent":30}}));
                    expected.used[1] = Some(30);
                    expected.reset = Some(reset * 1000);
                } else {
                    stream_frame(&mut stream, json!({"primary":{"reset_after_seconds":3600}}));
                    expected.reset = Some(*at + 3600000);
                }
            }
            Hold => {
                selected = vm2_schedcfg::codex::quota_grant(&vm);
                let other = boot_standby(&vm, None, t).0;
                let (sender, mut queue) = tokio::sync::mpsc::channel(1);
                let mut old = tap(
                    &other,
                    crate::wiring::build_codex_runtime_persist_hook(other.clone(), sender),
                    selected.clone(),
                );
                stream_frame(
                    &mut old,
                    json!({"primary":{"window_minutes":300,"used_percent":30}}),
                );
                pending = Some((other, drain(&mut queue)));
            }
            Replace => {
                let account = if seed % 2 == 1 { initial } else { "fake-a" };
                vm = versioned(account, seed * 16 + 2);
                vm["id"] = json!(ID);
                write_vm(&root, &vm);
                let grant = vm2_schedcfg::codex::quota_grant(&vm);
                if let Some(pg) = db {
                    let _ = pg
                        .codex_slot_runtime()
                        .replace_grant(ID, &grant)
                        .await
                        .unwrap()
                        .into_parts();
                }
                row = None;
                rotate_model(&engine, &vm, t);
                stream = tap(&engine, hook.clone(), grant);
                expected = Expected::default();
            }
            FlushOld => {
                let (other, events) = pending.take().unwrap();
                if db.is_some() {
                    flush_test_frames(&other, db, &mut row, events).await;
                }
            }
            Image | Ordinary => {
                let status = if matches!(op, Image) {
                    http::StatusCode::BAD_REQUEST
                } else {
                    http::StatusCode::OK
                };
                let observe = if matches!(op, Image) {
                    crate::p2_routes::observe_image_response
                } else {
                    FailoverRunner::apply_codex_response_on
                };
                let response = observe(
                    &engine,
                    Some(&hook),
                    KEY.into(),
                    (ID, &selected),
                    status,
                    &opening(),
                    status.is_client_error().then_some("{}"),
                );
                assert!(response.is_none() && rx.is_empty());
            }
            // Independent slots let the primary lease, stream and stale queue
            // stay in flight while these operations exercise the production paths.
            Race | Clock | Promotion | Recovery | Terminal | Revoked => {
                let pg = if let Some(db) = db {
                    let _ = db
                        .codex_slot_runtime()
                        .delete("vm-test")
                        .await
                        .unwrap()
                        .into_parts();
                    Some(vm2_store::Store::new(
                        db.db().clone(),
                        vm2_store::time::ManualClock::new((t + 1) as i64),
                        vm2_store::config::CacheConfig::from_env(),
                        Default::default(),
                    ))
                } else {
                    None
                };
                match op {
                    Race => round10::raced_frames(pg.as_ref(), t).await,
                    Clock => cross_millisecond(pg, t).await,
                    Promotion => round10::foreign_promotion(pg.as_ref(), t).await,
                    Recovery => failed_then_healthy(pg, t).await,
                    Terminal => round10::terminal_drop(pg.as_ref(), t).await,
                    Revoked => round10::delayed_dead(pg.as_ref(), t).await,
                    _ => unreachable!(),
                }
                *at += 1;
            }
            Import | Refresh => {
                let success = matches!(op, Refresh);
                let id = if success {
                    "fake-model-refresh"
                } else {
                    "fake-model-import"
                };
                let disk = late_grant_on(creds.0, creds.1, id, Some("fake-b"), success).await;
                assert_eq!(disk["status"], "running");
                assert_eq!(disk["codex"]["chatgpt_account_id"], "fake-b");
            }
        }
        if !rx.is_empty() {
            flush_test_frames(&engine, db, &mut row, drain(&mut rx)).await;
        }
        if let Some(pg) = db {
            row = pg.codex_slot_runtime().get(ID).await.unwrap();
        }
        let disk = read_vm(&root, ID);
        assert_eq!(disk, vm);
        let record = row.as_ref().map(|r| serde_json::to_value(r).unwrap());
        expected.check(&engine, &disk, record.as_ref(), *at);
    }
    std::fs::remove_dir_all(root).unwrap();
}

fn rotate_model(engine: &SchedulerEngine, vm: &Value, t: u64) {
    let snapshot = boot_standby(vm, None, t).0.config_snapshot();
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: engine.config_snapshot().config_version() + 1,
                config_snapshot: snapshot.raw.clone()
            })
            .applied
    );
    seed_scheduler_from_codex_slots(engine, [(vm.clone(), None)], t as i64);
}

#[tokio::test]
async fn generated_model_segments_are_free_to_interleave() {
    let _guard = PG_SLOT.lock().await;
    let count = std::env::var("CODEX_QUOTA_SEEDS")
        .map(|v| v.parse::<u64>().unwrap())
        .unwrap_or(4);
    let mut at = CLOCK_T0;
    let pg = fresh_database(at + count * 100000).await;
    if let Some(store) = &pg {
        // The independent promotion slot starts unversioned, even if a prior
        // fault-injection run stopped between replacement and fixture teardown.
        round10::reset_fixture(store).await;
        let _ = store
            .codex_slot_runtime()
            .delete(ID)
            .await
            .unwrap()
            .into_parts();
        store
            .db()
            .write()
            .await
            .unwrap()
            .execute("DELETE FROM codex_slot_revision WHERE vm_id=$1", &[&ID])
            .await
            .unwrap();
    }
    let (dir, runtime) = late_grant_fixture().await;
    for seed in 1..=count {
        generated(seed, &mut at, pg.as_ref(), (&dir, &runtime)).await;
    }
    std::fs::remove_dir_all(dir).unwrap();
}
