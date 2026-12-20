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
            assert!(
                node.schedulable,
                "retired credential locked the current node"
            );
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
                r["extra"]["codex_grant_version"].as_u64(),
                vm2_schedcfg::codex::grant_version(vm)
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
    CaptureHealth,
    Package,
    LateHealth,
    DrainHealth,
    Bind,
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
    refresh: &mut GatewaySlotCredRuntime,
) {
    let mut rng = seed;
    let (root, vm_store) = temp_vm_store("fake-model");
    let initial = "fake-b";
    let mut vm = versioned(initial, seed * 16 + 1);
    vm["id"] = json!(ID);
    write_vm(&root, &vm);
    // Construct the pre-046 data shape using a passive write without a generation.
    // The file already has a version. Only the PG row is unversioned.
    let mut legacy = vm.clone();
    legacy["codex"]
        .as_object_mut()
        .unwrap()
        .remove("_token_version");
    let legacy_engine = boot_standby(&legacy, None, *at).0;
    let (old_tx, mut old_rx) = tokio::sync::mpsc::channel(1);
    let mut old_tap = FailoverRunner::codex_rate_limit_tap_on(
        legacy_engine.clone(),
        Some(crate::wiring::build_codex_runtime_persist_hook(
            legacy_engine.clone(),
            old_tx,
        )),
        KEY.into(),
        ID,
        vm2_schedcfg::codex::quota_grant(&legacy),
    )
    .0;
    stream_frame(
        &mut old_tap,
        json!({"primary":{"window_minutes":300,"used_percent":100}}),
    );
    let mut row = None;
    let persistence = if let Some(pg) = db {
        let store = round11::persistence(pg).await;
        pg.db()
            .write()
            .await
            .unwrap()
            .batch_execute(
                "DELETE FROM codex_slot_runtime WHERE vm_id='fake-model';
             DELETE FROM codex_slot_revision WHERE vm_id='fake-model';
             DELETE FROM scheduler_node_penalties WHERE node_id='fake-model';
             DELETE FROM scheduler_credential_health_states WHERE node_id='fake-model';",
            )
            .await
            .unwrap();
        Some(store)
    } else {
        None
    };
    eprintln!("model seed={seed} step=0 op=Upgrade");
    flush_test_frames(&legacy_engine, db, &mut row, drain(&mut old_rx)).await;
    if let Some(pg) = db {
        row = pg.codex_slot_runtime().get(ID).await.unwrap();
    }
    let legacy_row = serde_json::to_value(row.as_ref().unwrap()).unwrap();
    let (engine, clock) = boot_standby(&vm, Some(&legacy_row), *at + 1);
    let mut expected = Expected {
        used: [Some(100), None],
        reset: None,
    };
    let mut selected = vm2_schedcfg::codex::quota_grant(&vm);
    if let Some(pg) = db {
        let _ = pg
            .codex_slot_runtime()
            .clear_refresh_error(ID, "2026-12-20T00:00:00Z", &selected)
            .await
            .unwrap()
            .into_parts();
    } else {
        row.as_mut().unwrap().extra["codex_grant_version"] = json!(selected.version);
    }
    if let Some(pg) = db {
        row = pg.codex_slot_runtime().get(ID).await.unwrap();
    }
    let claimed = serde_json::to_value(row.as_ref().unwrap()).unwrap();
    expected.check(&engine, &vm, Some(&claimed), *at + 1);
    let mut health_lease = None;
    let mut delayed_health = None;
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let hook = crate::wiring::build_codex_runtime_persist_hook(engine.clone(), tx);
    let tap = |owner: &Arc<SchedulerEngine>, hook, grant| {
        FailoverRunner::codex_rate_limit_tap_on(owner.clone(), Some(hook), KEY.into(), ID, grant).0
    };
    let mut stream = tap(&engine, hook.clone(), selected.clone());
    let mut lease = None;
    let mut pending: Option<(Arc<SchedulerEngine>, Vec<CodexRuntimePersistEvent>)> = None;
    let mut step = 0;
    // Separate draw stream keeps the previous regression seeds replayable. The
    // auxiliary slot can run while the main slot holds a lease or a stale batch.
    let mut schedule = seed ^ 0x4720;
    let disk_step = 1 + next(&mut schedule) % 25;
    let mixed_step = 1 + next(&mut schedule) % 25;
    let clear_step = 1 + next(&mut schedule) % 25;
    let upgrade_step = 1 + next(&mut schedule) % 25;
    let mut binding = seed ^ 0x4722;
    let [
        pending_step,
        guard_step,
        recover_step,
        schedule_step,
        fallback_step,
    ] = std::array::from_fn(|_| 1 + next(&mut binding) % 25);
    let mut review = seed ^ 0x4725;
    let mut reuse = seed ^ 0x4729;
    let recreate_step = 1 + next(&mut reuse) % 25;
    let column_step = 1 + next(&mut reuse) % 25;
    let mut legacy = seed ^ 0x4731;
    let legacy_step = 1 + next(&mut legacy) % 25;
    let relative_step = 1 + next(&mut legacy) % 25;
    let mut implicit = seed ^ 0x4736;
    let implicit_step = 1 + next(&mut implicit) % 25;
    let mut projected = seed ^ 0x4741;
    let projected_step = 1 + next(&mut projected) % 25;
    // Keep the earlier column-loss replay ahead of the missing-boundary case.
    let mut single = seed ^ 0x4745;
    let single_step = 11 + next(&mut single) % 15;
    let mut drains = seed ^ 0x4760;
    let drain_step = 11 + next(&mut drains) % 15;
    let mut gaps = seed ^ 0x4762;
    let gap_step = 1 + next(&mut gaps) % 25;
    let [
        late_step,
        scopes_step,
        manual_step,
        interrupted_step,
        evidence_step,
    ] = std::array::from_fn(|_| 1 + next(&mut review) % 25);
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
        vec![CaptureHealth, Package, LateHealth, DrainHealth],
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
        if step == pending_step {
            use round13::BindAt::*;
            let at = match seed % 3 {
                0 if db.is_some() => AfterBoth,
                1 => BeforeSecondEnqueue,
                _ => BeforeSecondStream,
            };
            let pct = 99 + (next(&mut binding) % 2) as u32;
            eprintln!("model seed={seed} step={step} op=PendingMerge {at:?} pct={pct}");
            round13::pending(db, creds, at, pct, true).await;
        }
        if let Some(pg) = db {
            if step == gap_step {
                let weekly = 1 + next(&mut gaps) % 94;
                let bind_first = seed.is_multiple_of(2);
                eprintln!(
                    "model seed={seed} step={step} op=MirrorGap weekly={weekly} bind_first={bind_first}"
                );
                round21::mirror_gap(pg, weekly, bind_first).await;
                let _ = round13::persistence(pg).await;
            }
            if step == drain_step {
                let clear_last = seed.is_multiple_of(2);
                let bind = next(&mut drains) % 3 != 0;
                eprintln!(
                    "model seed={seed} step={step} op=ReverseDrain clear_last={clear_last} bind={bind}"
                );
                round20::reverse_drain(pg, clear_last, bind).await;
                let _ = round13::persistence(pg).await;
            }
            if step == single_step {
                let case = round19::SINGLE_CASES[(seed as usize - 1) % round19::SINGLE_CASES.len()];
                let pct = 1 + (next(&mut single) % 94) as u32;
                eprintln!("model seed={seed} step={step} op=SingleWindow {case} pct={pct}");
                round19::single_window(pg, case, pct).await;
                let _ = round13::persistence(pg).await;
            }
            if step == projected_step {
                use round18::Input::*;
                let input = match seed % 3 {
                    1 => Secondary,
                    2 => Custom,
                    _ => Primary,
                };
                let pct = 1 + (next(&mut projected) % 94) as u32;
                eprintln!("model seed={seed} step={step} op=Projected {input:?} pct={pct}");
                round18::partial(pg, input, pct).await;
                let _ = round13::persistence(pg).await;
            }
            if step == relative_step {
                let seconds = 60 + next(&mut legacy) % 3600;
                eprintln!("model seed={seed} step={step} op=RelativeNoClock seconds={seconds}");
                round16::relative(pg, seconds, None).await;
                let _ = round13::persistence(pg).await;
            }
            if step == implicit_step {
                use round17::Input;
                let input = match seed % 3 {
                    0 => Input::Header,
                    1 => Input::Zero,
                    _ => Input::Relative,
                };
                let weekly = seed.is_multiple_of(2);
                let pct = 1 + (next(&mut implicit) % 94) as u32;
                eprintln!(
                    "model seed={seed} step={step} op=Implicit {input:?} weekly={weekly} pct={pct}"
                );
                round17::partial(pg, input, weekly, pct).await;
                let _ = round13::persistence(pg).await;
            }
            if step == legacy_step {
                let path = if seed.is_multiple_of(2) {
                    round16::Replacement::Package
                } else {
                    round16::Replacement::Anonymous
                };
                eprintln!("model seed={seed} step={step} op=LegacyReplacement path={path:?}");
                round16::legacy_replacement(pg, refresh, path).await;
                let _ = round13::persistence(pg).await;
            }
            if step == column_step {
                use round15::ColumnAt::*;
                let at = match seed % 3 {
                    1 => BeforeTap,
                    2 => DuringLease,
                    _ => AfterClaim,
                };
                let weekly = 40 + next(&mut reuse) % 50;
                eprintln!(
                    "model seed={seed} step={step} op=ColumnWeekly at={at:?} weekly={weekly}"
                );
                round15::column_weekly(pg, at, weekly).await;
                let _ = round13::persistence(pg).await;
            }
            if step == recreate_step {
                let (version, known) = match seed % 3 {
                    1 => (1, true),
                    2 => (2, true),
                    _ => (1, false),
                };
                eprintln!(
                    "model seed={seed} step={step} op=Recreate version={version} known={known}"
                );
                round15::recreate(pg, refresh, version, known).await;
                let _ = round13::persistence(pg).await;
            }
            if step == late_step {
                let timing = seed % 3;
                eprintln!("model seed={seed} step={step} op=Late401 timing={timing}");
                round14::late(pg, timing == 2, timing == 0).await;
                let _ = round13::persistence(pg).await;
            }
            if step == scopes_step {
                let delete = next(&mut review).is_multiple_of(2);
                eprintln!("model seed={seed} step={step} op=MixedScopes delete={delete}");
                round14::mixed(pg, delete).await;
                let _ = round13::persistence(pg).await;
            }
            if step == manual_step {
                let quota = next(&mut review).is_multiple_of(2);
                eprintln!("model seed={seed} step={step} op=ManualRefresh quota={quota}");
                round14::manual(pg, refresh, quota).await;
                let _ = round13::persistence(pg).await;
            }
            if step == interrupted_step {
                let io = next(&mut review).is_multiple_of(2);
                eprintln!("model seed={seed} step={step} op=InterruptedBinding io={io}");
                round14::interrupted(pg, refresh, io).await;
                let _ = round13::persistence(pg).await;
            }
            if step == evidence_step {
                let (column, marker) = match seed % 5 {
                    1 => ("fake-a", Some("fake-b")),
                    2 => ("fake-b", Some("fake-a")),
                    3 => ("fake-b", Some("fake-b")),
                    4 => ("fake-b", Some("")),
                    _ => ("fake-b", None),
                };
                eprintln!(
                    "model seed={seed} step={step} op=LegacyEvidence column={column} marker={marker:?}"
                );
                round14::evidence(pg, column, marker).await;
                let _ = round13::persistence(pg).await;
            }
            if step == guard_step {
                use round13::GuardAt::*;
                let (at, p, h) = match seed % 5 {
                    1 => (Committed, true, true),
                    2 => (Delayed, true, true),
                    3 => (Restored, false, true),
                    4 => (Restored, true, false),
                    _ => (BindFirst, true, true),
                };
                eprintln!("model seed={seed} step={step} op=OnlyGuard p={p} h={h}");
                round13::only_guard(pg, at, p, h).await;
            }
            if step == recover_step {
                let replace_file = seed.is_multiple_of(2);
                eprintln!("model seed={seed} step={step} op=Recover replace_file={replace_file}");
                round13::recover(pg, replace_file).await;
            }
            if step == schedule_step {
                let swap = next(&mut binding).is_multiple_of(2);
                eprintln!("model seed={seed} step={step} op=Schedule swap={swap}");
                round13::schedule(pg, swap).await;
            }
            if step == fallback_step {
                let first =
                    ["clear", "slot", "replace", "restore"][(next(&mut binding) % 4) as usize];
                eprintln!("model seed={seed} step={step} op=MissingId first={first}");
                round13::missing_id(pg, first, seed.is_multiple_of(2), true).await;
            }
        }
        if step == disk_step {
            eprintln!("model seed={seed} step={step} op=DiskBind");
            round12::disk_bind(db).await;
        }
        if db.is_some() && step == mixed_step {
            let first = match next(&mut schedule) % 3 {
                0 => Some(scheduler_proto::ErrorClass::RateLimit429),
                1 => Some(scheduler_proto::ErrorClass::QuotaExhausted),
                _ => None,
            };
            eprintln!("model seed={seed} step={step} op=MixedBatch first={first:?}");
            round12::mixed_batch(db, first, 1).await;
        }
        if db.is_some() && step == clear_step {
            let clear_ban = next(&mut schedule).is_multiple_of(2);
            eprintln!("model seed={seed} step={step} op=StaleClear ban={clear_ban}");
            round12::stale_clear(db, clear_ban, false).await;
        }
        if db.is_some() && step == upgrade_step {
            let operations = [
                "clear", "restore", "frame", "health", "other", "claimed", "foreign",
            ];
            let first = operations[next(&mut schedule) as usize % operations.len()];
            eprintln!("model seed={seed} step={step} op=UpgradeLegacy first={first}");
            round12::first_operation(db, first).await;
            round12::upgrade_health(db).await;
        }
        eprintln!("model seed={seed} step={step} t={t} op={op:?}");
        match op {
            CaptureHealth => {
                let other = boot_standby(&vm, None, t).0;
                let guard = acquire(&other).await;
                health_lease = Some((other, guard));
            }
            Package => {
                let previous = vm2_schedcfg::codex::grant_version(&vm).unwrap();
                vm = round11::package_write(db, &vm, "").await;
                assert_eq!(vm2_schedcfg::codex::grant_version(&vm), Some(previous + 1));
                write_vm(&root, &vm);
                row = None;
                expected = Expected::default();
                rotate_model(&engine, &vm, t);
                stream = tap(&engine, hook.clone(), vm2_schedcfg::codex::quota_grant(&vm));
                chains.push(vec![Bind]);
            }
            Bind => {
                let previous = vm2_schedcfg::codex::grant_version(&vm);
                // Hold an actual full-window event from the unnamed generation
                // across the refresh, independently of the old-engine queue.
                stream_frame(
                    &mut stream,
                    json!({"primary":{"window_minutes":300,"used_percent":100}}),
                );
                let pending = drain(&mut rx);
                assert_eq!(pending.len(), 1);
                let sync_first = db.is_none() || next(&mut schedule).is_multiple_of(2);
                vm = if db.is_some() {
                    crate::cp_routes::codex_cred_runtime::tests::refresh_identity(
                        creds.1, ID, &vm, "fake-b",
                    )
                    .await
                    .unwrap()
                } else {
                    crate::cp_routes::vm_codex::mirror_identity_for_test(&vm_store, &vm, "fake-b")
                        .await
                };
                assert_eq!(vm2_schedcfg::codex::grant_version(&vm), previous);
                assert_eq!(vm["codex"]["chatgpt_account_id"], "fake-b");
                if db.is_none()
                    && let Some(r) = row.as_mut()
                {
                    r.extra["codex_quota_account"] =
                        json!(vm2_schedcfg::codex::quota_grant(&vm).account_key);
                }
                write_vm(&root, &vm);
                eprintln!("model seed={seed} step={step} op=PendingBind sync_first={sync_first}");
                if sync_first {
                    rotate_model(&engine, &vm, t);
                }
                flush_test_frames(&engine, db, &mut row, pending).await;
                if let Some(pg) = db {
                    row = pg.codex_slot_runtime().get(ID).await.unwrap();
                }
                assert_eq!(row.as_ref().and_then(|r| r.used_5h_pct), Some(100.));
                if !sync_first {
                    rotate_model(&engine, &vm, t);
                }
                clock.set(t + 1);
                stream = tap(&engine, hook.clone(), vm2_schedcfg::codex::quota_grant(&vm));
                stream_frame(
                    &mut stream,
                    json!({"primary":{"window_minutes":300,"used_percent":80}}),
                );
                expected.used[0] = Some(80);
            }
            LateHealth => {
                let (other, guard) = health_lease.take().unwrap();
                round11::revoke(
                    guard,
                    Some(if seed.is_multiple_of(2) {
                        "refresh_token_reused"
                    } else {
                        "oauth_revoked"
                    }),
                );
                let batch = round11::health_batch(&other);
                assert_eq!(batch.credential_health_upserts.len(), 1);
                assert_eq!(
                    engine.hydrate_credential_health_states(&batch.credential_health_upserts),
                    0
                );
                delayed_health = Some(batch);
            }
            DrainHealth => {
                let batch = delayed_health.take().unwrap();
                if let Some(store) = &persistence {
                    store.persist_drain_batch(&batch).await.unwrap();
                    let health = store.load_credential_health_states(t).await.unwrap();
                    let penalties = store.load_active_node_penalties(t).await.unwrap();
                    assert!(health.iter().all(|h| h.node_key != KEY));
                    assert!(penalties.iter().all(|p| p.node_key != KEY));
                    let cold = boot_standby(&vm, None, t).0;
                    cold.hydrate_credential_health_states(&health);
                    assert!(
                        cold.live_snapshot()
                            .nodes
                            .iter()
                            .any(|n| n.node_key == KEY && n.schedulable)
                    );
                }
            }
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
                let account = vm["codex"]["chatgpt_account_id"].as_str().unwrap_or("");
                vm = versioned(
                    account,
                    vm2_schedcfg::codex::grant_version(&vm).unwrap() + 1,
                );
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
                // This chain starts at generation one. Give it an independent slot per seed.
                let disk = late_grant_on(
                    creds.0,
                    creds.1,
                    &format!("{id}-{seed}"),
                    Some("fake-b"),
                    success,
                )
                .await;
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
    let (dir, runtime) = late_grant_fixture().await;
    // Share the gateway pool across seeds. Each operation still installs the
    // exact engine on which its own lease was acquired.
    let (refresh_dir, mut refresh) = late_grant_fixture().await;
    for seed in 1..=count {
        generated(
            seed,
            &mut at,
            pg.as_ref(),
            (&dir, &runtime),
            Arc::get_mut(&mut refresh).unwrap(),
        )
        .await;
    }
    std::fs::remove_dir_all(refresh_dir).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
