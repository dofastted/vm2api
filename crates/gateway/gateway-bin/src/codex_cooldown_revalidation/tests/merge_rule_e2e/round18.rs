use super::*;
use round10::{acquire, reset_fixture, versioned};
use round13::can_acquire;
use vm2_schedcfg::codex::{
    codex_sample_time_ms, codex_window_reading, materialize_runtime_windows,
};

const SAMPLE: &str = "2027-01-15T08:00:00.000Z";
const R: &str = "2027-01-15T08:01:00Z";
const S: &str = "2027-01-15T08:02:00Z";

#[derive(Clone, Copy, Debug)]
pub(super) enum Input {
    Secondary,
    NoCopy,
    WithReset,
    Primary,
    Custom,
}
use Input::*;

impl Input {
    fn extra(self) -> Value {
        // Node extraFromRateLimit({secondary_window:{limit_window_seconds:604800,
        // used_percent:20}}, T). Missing keys and own nulls have different semantics.
        let mut extra = json!({
            "codex_usage_updated_at":SAMPLE,
            "codex_secondary_used_percent":20,
            "codex_secondary_reset_after_seconds":null,
            "codex_secondary_window_minutes":10080,
            "codex_secondary_reset_at":null,
            "codex_5h_used_percent":null,"codex_7d_used_percent":20,
            "codex_5h_reset_after_seconds":null,"codex_7d_reset_after_seconds":null,
            "codex_5h_window_minutes":null,"codex_7d_window_minutes":10080,
            "codex_5h_reset_at":null,"codex_7d_reset_at":null
        });
        match self {
            Secondary => {}
            NoCopy => extra
                .as_object_mut()
                .unwrap()
                .retain(|k, _| !k.starts_with("codex_5h_") && !k.starts_with("codex_7d_")),
            WithReset => {
                extra["codex_secondary_reset_at"] = json!(S);
                extra["codex_7d_reset_at"] = json!(S);
            }
            Primary | Custom => {
                extra
                    .as_object_mut()
                    .unwrap()
                    .retain(|k, _| !k.starts_with("codex_secondary_"));
                extra["codex_7d_used_percent"] = Value::Null;
                extra["codex_7d_window_minutes"] = Value::Null;
                extra["codex_5h_used_percent"] = json!(20);
                extra["codex_5h_window_minutes"] = json!(300);
                extra["codex_primary_used_percent"] = json!(20);
                extra["codex_primary_window_minutes"] = json!(300);
                extra["codex_primary_reset_at"] = Value::Null;
                extra["codex_primary_reset_after_seconds"] = Value::Null;
                if matches!(self, Custom) {
                    extra["codex_primary_window_minutes"] = json!(1440);
                    extra["codex_primary_used_percent"] = json!(10);
                    extra["codex_rate_limit_reached_type"] = Value::Null;
                }
            }
        }
        extra
    }

    fn pair(self, pct: u32) -> (u32, u32) {
        match self {
            Primary | Custom => (pct, 100),
            _ => (100, pct),
        }
    }

    fn vm(self) -> Value {
        let mut vm = versioned("fake-b", 2);
        let (five, week) = self.pair(20);
        vm["utilization_5h"] = json!(f64::from(five) / 100.0);
        vm["utilization_7d"] = json!(f64::from(week) / 100.0);
        vm["reset_5h"] = json!(R);
        vm["reset_7d"] = json!(S);
        vm["updated_at"] = json!(CLOCK_T0);
        if matches!(self, Custom) {
            vm["codex"]["extra"] = Primary.extra();
            vm["codex"]["extra"]["codex_usage_updated_at"] = json!("2027-01-15T07:59:55.000Z");
        }
        vm
    }
}

#[test]
fn review4741_materialize_twice() {
    for input in [Secondary, NoCopy, WithReset, Primary, Custom] {
        let (five, week) = input.pair(20);
        let used = [five, week].map(|pct| Some(f64::from(pct)));
        let materialize = |extra| {
            materialize_runtime_windows(extra, used, [Some(R), Some(S)], Some(SAMPLE), SAMPLE)
        };
        let once = materialize(input.extra());
        assert_eq!(materialize(once.clone()), once, "{input:?}");
        for (id, pct, reset) in [("5h", used[0], R), ("7d", used[1], S)] {
            let window = codex_window_reading(&once, id).unwrap();
            assert_eq!(window.used_percent, pct, "{input:?} {id}");
            assert_eq!(window.absolute_reset(), reset, "{input:?} {id}");
        }
    }
}

async fn state(engine: &SchedulerEngine) -> ((f32, f32), bool) {
    (windows(engine), can_acquire(engine).await)
}

pub(super) async fn partial(pg: &vm2_store::Store, input: Input, pct: u32) {
    let t = CLOCK_T0;
    let store = round14::persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-projected");
    let vm = input.vm();
    write_vm(&root, &vm);
    let (engine, clock) = boot_standby(&vm, None, t);
    let lease = acquire(&engine).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let (five, week) = input.pair(20);
    let extra = input.extra();
    pg.db().write().await.unwrap().execute(
        "INSERT INTO codex_slot_runtime(vm_id,chatgpt_account_id,used_5h_pct,used_7d_pct,reset_5h_at,reset_7d_at,usage_updated_at,updated_at,extra_json)
         VALUES ('vm-test','fake-b',$1,$2,$3,$4,$5,$5,$6)",
        &[&f64::from(five), &f64::from(week), &R, &S, &SAMPLE, &extra.to_string()],
    ).await.unwrap();
    let before = committed(Some(pg), &mut None).await;
    assert_eq!(before["extra"], extra);
    assert_eq!(before["used_5h_pct"].as_f64(), Some(f64::from(five)));
    assert_eq!(before["used_7d_pct"].as_f64(), Some(f64::from(week)));
    assert_eq!(before["reset_5h_at"], R);
    assert_eq!(before["reset_7d_at"], S);

    let mut original = Vec::new();
    for delta in [1, 3, 61000, 121000] {
        let disk = read_vm(&root, "vm-test");
        let cold = round17::cold(&store, &disk, &before, t + delta).await;
        original.push(state(&cold).await);
        assert_eq!(committed(Some(pg), &mut None).await, before);
        assert_eq!(disk, vm);
    }
    clock.set(t + 1);
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(before.clone()))],
        (t + 1) as i64,
    );
    control_plane_tick(&engine, &vm, Some(&before));
    let initial = state(&engine).await;
    clock.set(t + 2);
    let frame = match input {
        Primary | Custom => json!({"primary":{"window_minutes":300,"used_percent":pct}}),
        _ => json!({"secondary":{"window_minutes":10080,"used_percent":pct}}),
    };
    stream_frame(&mut tap, frame);
    flush_test_frames(&engine, Some(pg), &mut None, drain(&mut rx)).await;
    lease.commit();
    assert!(lease.release_ok(None, None, None).released);
    let row = committed(Some(pg), &mut None).await;
    let mut written = Vec::new();
    for delta in [3, 61000, 121000] {
        clock.set(t + delta);
        let disk = read_vm(&root, "vm-test");
        assert_eq!(disk, vm);
        control_plane_tick(&engine, &disk, Some(&row));
        let cold = round17::cold(&store, &disk, &row, t + delta).await;
        written.push((state(&engine).await, state(&cold).await));
        assert_eq!(committed(Some(pg), &mut None).await, row);
        assert_eq!(read_vm(&root, "vm-test"), vm);
    }
    std::fs::remove_dir_all(root).unwrap();
    let resets = ["reset_5h_at", "reset_7d_at"].map(|k| codex_sample_time_ms(row.get(k)));
    eprintln!(
        "{input:?} original={original:?} initial={initial:?} written={written:?} PG={}/{} resets={resets:?}",
        row["used_5h_pct"], row["used_7d_pct"]
    );
    let blocked = ((five as f32, week as f32), false);
    let expired = |weekly| ((0.0, weekly as f32), weekly < 100);
    let free = expired(0);
    assert_eq!(original, [blocked, blocked, expired(week), free]);
    assert_eq!(initial, blocked);
    let (five, week) = input.pair(pct);
    let after = ((five as f32, week as f32), false);
    assert_eq!(
        written,
        [(after, after), (expired(week), expired(week)), (free, free)]
    );
    assert_eq!(row["used_5h_pct"].as_f64(), Some(f64::from(five)));
    assert_eq!(row["used_7d_pct"].as_f64(), Some(f64::from(week)));
    assert_eq!(
        resets,
        [Some((t + 60000) as i64), Some((t + 120000) as i64)]
    );
    reset_fixture(pg).await;
}

async fn case(input: Input) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 121000).await.unwrap();
    partial(&pg, input, 40).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4741_secondary_with_weekly_copy() {
    case(Secondary).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4741_secondary_without_copy() {
    case(NoCopy).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4741_secondary_with_reset() {
    case(WithReset).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4741_primary_with_five_hour_copy() {
    case(Primary).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4741_custom_with_five_hour_copy() {
    case(Custom).await;
}
