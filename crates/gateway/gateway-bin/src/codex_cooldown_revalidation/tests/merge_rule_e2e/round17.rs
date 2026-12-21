use super::*;
use crate::handover::hydrate_scheduler_state_from_store;
use round10::{acquire, reset_fixture, versioned};
use round13::{can_acquire, threshold};
use vm2_schedcfg::codex::{codex_sample_time_ms, materialize_runtime_windows};

const SAMPLE: &str = "2027-01-15T08:00:00.000Z";
const RESET: &str = "2027-01-15T08:01:00Z";

#[derive(Clone, Copy, Debug)]
pub(super) enum Input {
    Header,
    Zero,
    Relative,
    Occupied,
}
use Input::*;

impl Input {
    fn extra(self, weekly: bool, pct: u32) -> Value {
        // With the other role explicitly assigned, the implicit role flips.
        let (role, other) = if weekly == matches!(self, Occupied) {
            ("secondary", "primary")
        } else {
            ("primary", "secondary")
        };
        let mut extra = json!({format!("codex_{role}_used_percent"): pct});
        let seconds = format!("codex_{role}_reset_after_seconds");
        match self {
            Header => {
                extra[format!("codex_{role}_window_minutes")] = Value::Null;
                extra[format!("codex_{role}_reset_at")] = Value::Null;
                extra[seconds] = Value::Null;
                extra["codex_rate_limit_reached_type"] = Value::Null;
                extra["codex_usage_updated_at"] = json!(SAMPLE);
            }
            Zero => {
                extra[seconds] = json!(0);
                extra["codex_usage_updated_at"] = json!(SAMPLE);
            }
            Relative => extra[seconds] = json!(60),
            Occupied => {
                extra[seconds] = json!(0);
                extra[format!("codex_{other}_window_minutes")] =
                    json!(if weekly { 300 } else { 10080 });
                extra[format!("codex_{other}_used_percent")] = json!(20);
                extra["codex_usage_updated_at"] = json!(CLOCK_T0 - 5000);
            }
        }
        extra
    }
}

#[test]
fn review4736_materialize_twice() {
    for weekly in [false, true] {
        let (used, resets) = if weekly {
            ([None, Some(100.0)], [None, Some(RESET)])
        } else {
            ([Some(100.0), None], [Some(RESET), None])
        };
        let materialize =
            |extra| materialize_runtime_windows(extra, used, resets, Some(SAMPLE), SAMPLE);
        for input in [Zero, Relative, Header, Occupied] {
            let once = materialize(input.extra(weekly, 100));
            assert_eq!(materialize(once.clone()), once, "{input:?} weekly={weekly}");
            for role in ["primary", "secondary"] {
                let owner = once[format!("codex_{role}_used_percent")] == 100;
                let reset = &once[format!("codex_{role}_reset_at")];
                if owner {
                    assert_eq!(reset, RESET);
                } else {
                    assert!(reset.is_null());
                }
            }
        }
    }
}

async fn insert(pg: &vm2_store::Store, window: &str, pct: u32, extra: Value) -> Value {
    let sql = format!(
        "INSERT INTO codex_slot_runtime(vm_id,chatgpt_account_id,used_{window}_pct,reset_{window}_at,usage_updated_at,updated_at,extra_json)
         VALUES ('vm-test','fake-b',{pct},$1,$2,$2,$3)"
    );
    pg.db()
        .write()
        .await
        .unwrap()
        .execute(&sql, &[&RESET, &SAMPLE, &extra.to_string()])
        .await
        .unwrap();
    let row = committed(Some(pg), &mut None).await;
    assert_eq!(row["extra"], extra);
    row
}

pub(super) async fn cold(
    store: &gateway_store::SchedulerPersistenceStore,
    disk: &Value,
    row: &Value,
    at: u64,
) -> Arc<SchedulerEngine> {
    let engine = boot_standby(disk, Some(row), at).0;
    hydrate_scheduler_state_from_store(&engine, store, "fake-implicit")
        .await
        .unwrap();
    control_plane_tick(&engine, disk, Some(row));
    engine
}

async fn limit_case(input: Input, explicit: bool) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 61000).await.unwrap();
    let store = round14::persistence(&pg).await;
    let (root, _files) = temp_vm_store("fake-implicit-limit");
    let vm = versioned("fake-b", 2);
    write_vm(&root, &vm);
    let mut extra = input.extra(false, 96);
    if explicit {
        extra["codex_secondary_window_minutes"] = json!(300);
    }
    let row = insert(&pg, "5h", 96, extra).await;
    assert_eq!(row["used_5h_pct"].as_f64(), Some(96.0));
    assert_eq!(row["reset_5h_at"], RESET);
    assert!(row["used_7d_pct"].is_null() && row["reset_7d_at"].is_null());
    let (engine, clock) = boot_standby(&vm, Some(&row), CLOCK_T0);
    let mut states = Vec::new();
    for delta in [1, 3, 61000] {
        clock.set(CLOCK_T0 + delta);
        let disk = read_vm(&root, "vm-test");
        control_plane_tick(&engine, &disk, Some(&row));
        let restored = cold(&store, &disk, &row, CLOCK_T0 + delta).await;
        for node in [&engine, &restored] {
            threshold(node);
            assert_eq!(node.config_snapshot().raw.codex_quota.limit_7d, 1.0);
            states.push((windows(node), can_acquire(node).await));
        }
        assert_eq!(committed(Some(&pg), &mut None).await, row);
        assert_eq!(read_vm(&root, "vm-test"), vm);
    }
    std::fs::remove_dir_all(root).unwrap();
    let blocked = ((96.0, 0.0), false);
    let free = ((0.0, 0.0), true);
    assert_eq!(
        states,
        [blocked, blocked, blocked, blocked, free, free],
        "{input:?} explicit={explicit}"
    );
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_limit_zero() {
    limit_case(Zero, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_limit_relative() {
    limit_case(Relative, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_limit_header() {
    limit_case(Header, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_limit_explicit_control() {
    for input in [Zero, Relative, Header] {
        limit_case(input, true).await;
    }
}

pub(super) async fn partial(pg: &vm2_store::Store, input: Input, weekly: bool, pct: u32) {
    let t = CLOCK_T0;
    let store = round14::persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-implicit-partial");
    let vm = versioned("fake-b", 2);
    write_vm(&root, &vm);
    let (engine, clock) = boot_standby(&vm, None, t);
    let lease = acquire(&engine).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let (target, other) = if weekly { ("7d", "5h") } else { ("5h", "7d") };
    let before = insert(pg, target, 100, input.extra(weekly, 100)).await;
    clock.set(t + 1);
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(before.clone()))],
        (t + 1) as i64,
    );
    control_plane_tick(&engine, &vm, Some(&before));
    let initial = (windows(&engine), can_acquire(&engine).await);
    clock.set(t + 2);
    let frame = if weekly {
        json!({"primary":{"window_minutes":300,"used_percent":pct}})
    } else {
        json!({"secondary":{"window_minutes":10080,"used_percent":pct}})
    };
    stream_frame(&mut tap, frame);
    flush_test_frames(&engine, Some(pg), &mut None, drain(&mut rx)).await;
    lease.commit();
    assert!(lease.release_ok(None, None, None).released);
    let row = committed(Some(pg), &mut None).await;
    let mut states = Vec::new();
    for delta in [3, 61000] {
        clock.set(t + delta);
        let disk = read_vm(&root, "vm-test");
        assert_eq!(disk, vm);
        control_plane_tick(&engine, &disk, Some(&row));
        let restored = cold(&store, &disk, &row, t + delta).await;
        for node in [&engine, &restored] {
            states.push((windows(node), can_acquire(node).await));
        }
        assert_eq!(committed(Some(pg), &mut None).await, row);
        assert_eq!(read_vm(&root, "vm-test"), vm);
    }
    std::fs::remove_dir_all(root).unwrap();
    let resets = ["reset_5h_at", "reset_7d_at"].map(|k| codex_sample_time_ms(row.get(k)));
    eprintln!(
        "{input:?} {target} initial={initial:?} states={states:?} PG={}/{} resets={resets:?}",
        row["used_5h_pct"], row["used_7d_pct"]
    );
    let pair = |a, b| if weekly { (b, a) } else { (a, b) };
    let old = if matches!(input, Occupied) { 20.0 } else { 0.0 };
    assert_eq!(initial, (pair(100.0, old), false));
    let blocked = (pair(100.0, pct as f32), false);
    let free = (pair(0.0, pct as f32), true);
    assert_eq!(states, [blocked, blocked, free, free]);
    assert_eq!(row[format!("used_{target}_pct")].as_f64(), Some(100.0));
    assert_eq!(
        row[format!("used_{other}_pct")].as_f64(),
        Some(f64::from(pct))
    );
    assert_eq!(resets[usize::from(weekly)], Some((t + 60000) as i64));
    assert!(row[format!("reset_{other}_at")].is_null());
    assert_eq!(row["extra"][format!("codex_{target}_reset_sampled_at")], t);
    assert_eq!(row["extra"][format!("codex_{other}_sampled_at")], t + 2);
    reset_fixture(pg).await;
}

async fn partial_case(input: Input, weekly: bool) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 61000).await.unwrap();
    partial(&pg, input, weekly, 40).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_partial_5h_header() {
    partial_case(Header, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_partial_5h_zero() {
    partial_case(Zero, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_partial_5h_relative() {
    partial_case(Relative, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_partial_7d_header() {
    partial_case(Header, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_partial_7d_zero() {
    partial_case(Zero, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_partial_7d_relative() {
    partial_case(Relative, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_occupied_5h() {
    partial_case(Occupied, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4736_occupied_7d() {
    partial_case(Occupied, true).await;
}
