use super::*;
use gateway_upstream::lease_guard::LeaseGuard;
use round10::{acquire, reset_fixture};
use vm2_schedcfg::codex::{
    codex_sample_time_ms, codex_window_reading, materialize_runtime_windows,
};

const SAMPLE: &str = "2027-01-15T08:00:00.000Z";
// Captured at CodexRuntimeStore.put after persistCodexQuotaSnapshot with an empty
// cache. Both constructors report 20%, primary 300m +60s or secondary 10080m
// +120s. Rate absolute uses epoch seconds; noTop omits the file's 5h reset.
const SINGLE: &str = include_str!("round19_single_window.json");
pub(super) const SINGLE_CASES: [&str; 7] = [
    "primary_relative",
    "secondary_relative",
    "primary_absolute",
    "secondary_absolute",
    "primary_headers",
    "secondary_headers",
    "primary_noTop",
];

#[derive(serde::Deserialize)]
struct Fixture {
    vm: Value,
    extra: Value,
    used: [u32; 2],
    resets: [Option<String>; 2],
}

fn fixture(source: &str, case: &str) -> Fixture {
    let mut samples: std::collections::BTreeMap<String, Fixture> =
        serde_json::from_str(source).unwrap();
    samples.remove(case).unwrap()
}

impl Fixture {
    fn check_materialization(&self, case: &str) {
        let project = |extra| {
            materialize_runtime_windows(
                extra,
                self.used.map(|pct| Some(f64::from(pct))),
                self.resets.each_ref().map(Option::as_deref),
                Some(SAMPLE),
                SAMPLE,
            )
        };
        let once = project(self.extra.clone());
        let twice = project(once.clone());
        for (i, id) in ["5h", "7d"].into_iter().enumerate() {
            let first = codex_window_reading(&once, id).unwrap();
            let second = codex_window_reading(&twice, id).unwrap();
            assert_eq!(first, second, "{case} {id}");
            assert_eq!(
                first.used_percent,
                Some(f64::from(self.used[i])),
                "{case} {id}"
            );
            assert_eq!(first.absolute_reset(), json!(self.resets[i]), "{case} {id}");
            if self.resets[i].is_none() {
                assert_eq!(first.reset_after_seconds, None, "{case} {id}");
            }
        }
        assert_eq!(once, twice, "{case}");
    }
}

#[test]
fn review4745_single_window_materializes_once() {
    for case in SINGLE_CASES {
        fixture(SINGLE, case).check_materialization(case);
    }
}

type State = ((f32, f32), bool);

// A successful check must give its seat back before the next simulated tick.
async fn state(engine: &Arc<SchedulerEngine>) -> State {
    let id = format!("fake-check-{}", uuid::Uuid::new_v4());
    let request = serde_json::from_value(json!({
        "request_id":id, "origin_pool_id":"__virtual_codex__",
        "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
        "model":"gpt-5", "session_id":id, "skip_session_gate":true, "no_queue":true
    }))
    .unwrap();
    let reading = windows(engine);
    let Ok(lease) = engine.acquire(request).await else {
        return (reading, false);
    };
    let guard = LeaseGuard::new(engine.clone(), lease.lease_id);
    guard.commit();
    assert!(guard.release_ok(None, None, None).released);
    (reading, true)
}

async fn partial(pg: &vm2_store::Store, case: &str, input: Fixture, frame_index: usize, pct: u32) {
    let t = CLOCK_T0;
    let store = round14::persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-single-window");
    let vm = &input.vm;
    write_vm(&root, vm);
    let (engine, clock) = boot_standby(vm, None, t);
    let lease = acquire(&engine).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let [five, week] = input.used.map(f64::from);
    pg.db().write().await.unwrap().execute(
        "INSERT INTO codex_slot_runtime(vm_id,chatgpt_account_id,used_5h_pct,used_7d_pct,reset_5h_at,reset_7d_at,usage_updated_at,updated_at,extra_json)
         VALUES ('vm-test','fake-b',$1,$2,$3,$4,$5,$5,$6)",
        &[&five, &week, &input.resets[0], &input.resets[1], &SAMPLE, &input.extra.to_string()],
    ).await.unwrap();
    let before = committed(Some(pg), &mut None).await;
    assert_eq!(before["extra"], input.extra);
    assert_eq!(before["used_5h_pct"], five);
    assert_eq!(before["used_7d_pct"], week);
    assert_eq!(before["reset_5h_at"], json!(input.resets[0]));
    assert_eq!(before["reset_7d_at"], json!(input.resets[1]));
    let mut original = Vec::new();
    for delta in [1, 3, 61000, 121000] {
        let disk = read_vm(&root, "vm-test");
        assert_eq!(&disk, vm);
        let cold = round17::cold(&store, &disk, &before, t + delta).await;
        original.push(state(&cold).await);
        assert_eq!(committed(Some(pg), &mut None).await, before);
    }
    clock.set(t + 1);
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(before.clone()))],
        (t + 1) as i64,
    );
    control_plane_tick(&engine, vm, Some(&before));
    let initial = state(&engine).await;
    clock.set(t + 2);
    let frame = if frame_index == 0 {
        json!({"primary":{"window_minutes":300,"used_percent":pct}})
    } else {
        json!({"secondary":{"window_minutes":10080,"used_percent":pct}})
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
        assert_eq!(&disk, vm);
        control_plane_tick(&engine, &disk, Some(&row));
        let cold = round17::cold(&store, &disk, &row, t + delta).await;
        written.push((state(&engine).await, state(&cold).await));
        assert_eq!(committed(Some(pg), &mut None).await, row);
        assert_eq!(&read_vm(&root, "vm-test"), vm);
    }
    std::fs::remove_dir_all(root).unwrap();
    reset_fixture(pg).await;
    eprintln!(
        "{case} original={original:?} initial={initial:?} written={written:?} PG={}/{} resets={}/{}",
        row["used_5h_pct"], row["used_7d_pct"], row["reset_5h_at"], row["reset_7d_at"]
    );
    let expected = |mut used: [u32; 2], delta| {
        for (i, reset) in input.resets.iter().enumerate() {
            if reset.is_some() && delta >= [60000, 120000][i] {
                used[i] = 0;
            }
        }
        (
            (used[0] as f32, used[1] as f32),
            used.into_iter().all(|v| v < 95),
        )
    };
    assert_eq!(
        original,
        [1, 3, 61000, 121000].map(|d| expected(input.used, d))
    );
    assert_eq!(initial, expected(input.used, 1));
    let mut after = input.used;
    after[frame_index] = pct;
    assert_eq!(
        written,
        [3, 61000, 121000].map(|d| (expected(after, d), expected(after, d)))
    );
    for (i, id) in ["5h", "7d"].into_iter().enumerate() {
        assert_eq!(row[format!("used_{id}_pct")], f64::from(after[i]));
        let reset = &row[format!("reset_{id}_at")];
        assert_eq!(reset.is_null(), input.resets[i].is_none());
        assert_eq!(
            codex_sample_time_ms(Some(reset)),
            codex_sample_time_ms(Some(&json!(input.resets[i])))
        );
    }
    input.check_materialization(case);
}

pub(super) async fn single_window(pg: &vm2_store::Store, case: &str, pct: u32) {
    let index = usize::from(case.starts_with("secondary"));
    partial(pg, case, fixture(SINGLE, case), index, pct).await;
}

macro_rules! single_case {
    ($name:ident, $case:literal) => {
        #[tokio::test]
        #[ignore = "isolated PG18"]
        async fn $name() {
            let _guard = PG_SLOT.lock().await;
            let pg = fresh_database(CLOCK_T0 + 121000).await.unwrap();
            single_window(&pg, $case, 40).await;
        }
    };
}

single_case!(review4745_primary_relative, "primary_relative");
single_case!(review4745_secondary_relative, "secondary_relative");
single_case!(review4745_primary_absolute, "primary_absolute");
single_case!(review4745_secondary_absolute, "secondary_absolute");
single_case!(review4745_primary_headers, "primary_headers");
single_case!(review4745_secondary_headers, "secondary_headers");
single_case!(review4745_primary_without_file_reset, "primary_noTop");

// Node retained the normalized 20% from T-5s, but extraFromCodexHeaders
// explicitly cleared the role percentage. Only the other window gets a frame.
const MISSING: &str = include_str!("round19_missing_usage.json");

#[test]
fn review4745_missing_usage_materializes_once() {
    let samples: std::collections::BTreeMap<String, Fixture> =
        serde_json::from_str(MISSING).unwrap();
    assert_eq!(samples.len(), 6);
    for (case, sample) in samples {
        sample.check_materialization(&case);
    }
}

macro_rules! missing_case {
    ($name:ident, $case:literal) => {
        #[tokio::test]
        #[ignore = "isolated PG18"]
        async fn $name() {
            let _guard = PG_SLOT.lock().await;
            let pg = fresh_database(CLOCK_T0 + 121000).await.unwrap();
            let index = usize::from($case.starts_with("primary"));
            partial(&pg, $case, fixture(MISSING, $case), index, 40).await;
        }
    };
}

missing_case!(review4745_primary_missing, "primary_missing");
missing_case!(
    review4745_primary_missing_relative,
    "primary_missingRelative"
);
missing_case!(
    review4745_primary_missing_absolute,
    "primary_missingAbsolute"
);
missing_case!(review4745_secondary_missing, "secondary_missing");
missing_case!(
    review4745_secondary_missing_relative,
    "secondary_missingRelative"
);
missing_case!(
    review4745_secondary_missing_absolute,
    "secondary_missingAbsolute"
);
