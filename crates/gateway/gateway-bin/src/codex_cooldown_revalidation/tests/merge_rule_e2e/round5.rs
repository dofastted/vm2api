use super::*;
use crate::cp_routes::vm_codex::persist_probe_answer_for_test;
use crate::wiring::quota_pg_tests::flush_test_frames;
use gateway_upstream::codex_rate_limits::CodexRateLimitTap;
use gateway_upstream::quota_headers::CodexRuntimePersistEvent;
use gateway_upstream::quota_headers::extract_codex_runtime_persist_event;
use std::sync::Arc;
use tokio::sync::mpsc::{Receiver, Sender};
use vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord;

// A real in-stream observer: SSE bytes through `observe`, the production tap callback and the
// production write-behind hook, on the engine the test drives.
pub(super) fn stream_tap(
    engine: &Arc<SchedulerEngine>,
    tx: &Sender<CodexRuntimePersistEvent>,
) -> CodexRateLimitTap {
    gateway_upstream::FailoverRunner::codex_rate_limit_tap_on(
        Arc::clone(engine),
        Some(crate::wiring::build_codex_runtime_persist_hook(
            engine.clone(),
            tx.clone(),
        )),
        NodeKey::from(NODE_KEY),
        "vm-test",
        engine.config_snapshot().codex_grant(NODE_KEY).unwrap(),
    )
    .0
}

pub(super) fn stream_frame(tap: &mut CodexRateLimitTap, limits: Value) {
    let frame = json!({"type": "codex.rate_limits", "rate_limits": limits});
    tap.observe(format!("event: response\ndata: {frame}\n\n").as_bytes());
}

/// A standby: booted from the records committed at that moment and seeded like a restart.
pub(super) fn boot_standby(
    vm: &Value,
    persisted: Option<&Value>,
    now: u64,
) -> (Arc<SchedulerEngine>, Arc<scheduler_core::ManualClock>) {
    let (engine, clock) = boot_codex_engine_from_records(vm, persisted);
    clock.set(now);
    seed_scheduler_from_codex_slots(&engine, [(vm.clone(), persisted.cloned())], now as i64);
    (Arc::new(engine), clock)
}

pub(super) fn drain(rx: &mut Receiver<CodexRuntimePersistEvent>) -> Vec<CodexRuntimePersistEvent> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

#[derive(Clone, Copy, Debug)]
enum Event {
    /// Two streams of the slot report the same 5h window at the same millisecond (30, then 100).
    TwoStreams,
    /// The first of those streams later reports only 7d; its event carries the stale 5h = 30.
    StreamWeekly,
    /// The same stream then reports only a new 5h reset (`window_minutes` + `reset_at`, no
    /// utilization). Its event carries the stream's stale 5h = 30 without sampling it again.
    StreamReset,
    Passive,
    Opening,
    TiedPassive,
    TiedProbe,
    CreditProbe,
    TiedCreditFrame,
    Tick,
    Probe,
    Credits,
    Weekly,
    Reset,
    Custom,
    Limited,
    RefreshError,
    Switch,
    /// Back to the account before the last `Switch` (B→A→B); the interim account wrote nothing.
    SwitchBack,
    SwitchParked,
    OldFrame,
    Future,
    Gate,
    FutureSample(u64, bool),
    /// A probe whose 5h / 7d windows are sampled a day ahead (+ offset) of the base, 5h = pct.
    FutureWindow(u64, u64),
    Restart,
    /// The standby boots now from the committed disk and row (no time passes).
    StandbyBoot,
    /// The standby, which never saw the leader's traffic, takes over through the reseed.
    Promotion,
}

use Event::*;

// Each account tenure starts a new history. Replay the log independently for each column.
// Values are integral percentages, absolute reset milliseconds and the credits flag (0/1).
type Values = [Option<u64>; 5];

fn replay(log: &[(u64, u64, bool, Values)]) -> Values {
    let mut times = [None; 5];
    let mut result = [None; 5];
    // Per field: a future stamp at or below the highest one seen keeps its first clamp.
    let mut highest_future = [None; 5];
    for &(raw, now, passive, fields) in log {
        let at = raw.min(now);
        for (i, value) in fields.into_iter().enumerate() {
            if value.is_some() && raw > now {
                if highest_future[i].is_some_and(|highest| raw <= highest) {
                    continue;
                }
                highest_future[i] = Some(raw);
            }
            if value.is_some() && times[i].is_none_or(|old| at > old || (at == old && passive)) {
                times[i] = Some(at);
                result[i] = value;
            }
        }
    }
    result
}

fn check_node(engine: &SchedulerEngine, expected: Values, context: &str) {
    let node = live_node(engine);
    let rt = engine.config_snapshot();
    let state = rt.get_node_rt(NODE_KEY).unwrap().inner.lock();
    assert_eq!(
        (
            node.quota_util_5h_pct,
            node.quota_util_7d_pct,
            state.quota_reset_5h_at_ms,
            state.quota_reset_7d_at_ms,
            state.has_spendable_credits_live
        ),
        (
            expected[0].unwrap_or(0) as f32,
            expected[1].unwrap_or(0) as f32,
            expected[2],
            expected[3],
            expected[4].map(|v| v == 1)
        ),
        "{context} live"
    );
}

pub(super) type Row = Option<CodexSlotRuntimeRecord>;

// CI uses the existing in-memory row fixture. On PG the same closure receives the
// locked row, and the assertions read the committed data through a fresh query.
pub(super) async fn merge_row(
    pg: Option<&vm2_store::Store>,
    row: &mut Row,
    merge: impl FnOnce(Row) -> Row,
) {
    if let Some(store) = pg {
        let _ = store
            .codex_slot_runtime()
            .merge_with("vm-test", &scheduler_proto::CodexGrant::default(), merge)
            .await
            .unwrap()
            .into_parts();
    } else if let Some(mut saved) = merge(row.clone()) {
        // The revision `merge_with` stamps under the lock.
        let rev = vm2_store::repos::codex_slot_runtime::row_revision(row.as_ref()) + 1;
        vm2_store::repos::codex_slot_runtime::set_row_revision(&mut saved, rev);
        *row = Some(saved);
    }
}

async fn run(seed: u64, events: &[Event], pg: Option<&vm2_store::Store>) {
    let writer = vm2_store::time::ManualClock::new(CLOCK_T0 as i64);
    let timed_store = pg.map(|store| {
        vm2_store::Store::new(
            store.db().clone(),
            writer.clone(),
            vm2_store::config::CacheConfig::from_env(),
            Default::default(),
        )
    });
    let pg = timed_store.as_ref();
    if let Some(store) = pg {
        let _ = store
            .codex_slot_runtime()
            .delete("vm-test")
            .await
            .unwrap()
            .into_parts();
    }
    let (root, store) = temp_vm_store(&format!("round5-{seed}"));
    let mut vm = codex_vm_with_account("fake-a");
    write_vm(&root, &vm);
    let (engine, mut clock) = boot_codex_engine_from_records(&vm, None);
    let mut engine = Arc::new(engine);
    let (mut standby, mut standby_clock) = boot_standby(&vm, None, CLOCK_T0);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let mut stream = None;
    let mut row: Option<CodexSlotRuntimeRecord> = None;
    let mut log = Vec::new();
    let mut disk_log = Vec::new();
    // The previous tenure's history, and whether the current account has written since.
    let mut stashed = None;
    let mut tenure_writes = false;
    // The account a refresh error was last recorded for in the current row, if any.
    let mut error_owner: Option<String> = None;
    let mut previous = codex_vm_with_account("fake-previous");
    let mut now = CLOCK_T0;
    let mut future_base = CLOCK_T0;
    for (i, &event) in events.iter().enumerate() {
        if i > 0
            && !matches!(
                event,
                TiedPassive | TiedProbe | TiedCreditFrame | Tick | SwitchParked | StandbyBoot
            )
        {
            now += 1000;
        }
        clock.set(now);
        standby_clock.set(now);
        writer.set(now as i64);
        let pct = (seed.wrapping_mul(31) + i as u64 * 17) % 98 + 2;
        let mut values = [None; 5];
        let mut at = now;
        match event {
            TwoStreams => {
                let (mut first, mut second) = (stream_tap(&engine, &tx), stream_tap(&engine, &tx));
                let reset = now / 1000 + 3600;
                for (tap, pct) in [(&mut first, 30), (&mut second, 100)] {
                    stream_frame(
                        tap,
                        json!({"primary": {"window_minutes": 300, "used_percent": pct, "reset_at": reset}}),
                    );
                }
                values[0] = Some(100);
                values[2] = Some(reset * 1000);
                stream = Some(first);
                flush_test_frames(&engine, pg, &mut row, drain(&mut rx)).await;
            }
            StreamWeekly => {
                let reset = now / 1000 + 86_400;
                let mut first = stream.take().expect("TwoStreams opened the stream");
                stream_frame(
                    &mut first,
                    json!({"secondary": {"window_minutes": 10080, "used_percent": 42, "reset_at": reset}}),
                );
                values[1] = Some(42);
                values[3] = Some(reset * 1000);
                stream = Some(first);
                flush_test_frames(&engine, pg, &mut row, drain(&mut rx)).await;
            }
            StreamReset => {
                let reset = now / 1000 + 4200;
                let mut first = stream.take().expect("TwoStreams opened the stream");
                stream_frame(
                    &mut first,
                    json!({"primary": {"window_minutes": 300, "reset_at": reset}}),
                );
                values[2] = Some(reset * 1000);
                stream = Some(first);
                flush_test_frames(&engine, pg, &mut row, drain(&mut rx)).await;
            }
            Passive | TiedPassive | TiedCreditFrame | Reset | Custom | Limited | OldFrame => {
                let mut status = http::StatusCode::OK;
                let headers = match event {
                    TiedCreditFrame => {
                        values[4] = Some(0);
                        credits_headers("false", "false")
                    }
                    Reset => {
                        values[2] = Some(now + 3_500_000);
                        header_map(&[
                            ("x-codex-primary-window-minutes", "300"),
                            ("x-codex-primary-reset-after-seconds", "3500"),
                        ])
                    }
                    Custom => {
                        values[0] = Some(pct);
                        header_map(&[
                            ("x-codex-primary-window-minutes", "300"),
                            ("x-codex-primary-used-percent", &pct.to_string()),
                            ("x-codex-secondary-window-minutes", "1440"),
                            ("x-codex-secondary-used-percent", "20"),
                        ])
                    }
                    Limited => {
                        status = http::StatusCode::TOO_MANY_REQUESTS;
                        http::HeaderMap::new()
                    }
                    OldFrame => codex_rate_limit_headers("13", "14"),
                    _ => {
                        values = [
                            Some(100),
                            Some(42),
                            Some(now + 3_600_000),
                            Some(now + 86_400_000),
                            None,
                        ];
                        codex_rate_limit_headers("100", "42")
                    }
                };
                let old = matches!(event, OldFrame);
                let owner = if old { &previous } else { &vm };
                let mut frame = extract_codex_runtime_persist_event(
                    &scheduler_proto::CodexGrant::default(),
                    "vm-test",
                    status,
                    &headers,
                    None,
                    if old { now - 2000 } else { now },
                )
                .unwrap();
                frame.grant.account_key =
                    vm2_schedcfg::codex::resolve_codex_account_session_key(owner).into();
                let mut frames = Vec::new();
                if matches!(event, TiedPassive) {
                    let opening = codex_rate_limit_headers("31", "41");
                    push_traffic_headers(&engine, &opening);
                    let mut first = passive_event(&opening, now);
                    first.grant.account_key = frame.grant.account_key.clone();
                    frames.push(first);
                }
                if !old && status.is_success() {
                    push_traffic_headers(&engine, &headers);
                }
                frames.push(frame);
                flush_test_frames(&engine, pg, &mut row, frames).await;
            }
            Probe | Opening | TiedProbe | CreditProbe | Credits | Weekly | Future | Gate
            | FutureSample(..) | FutureWindow(..) => {
                at = match event {
                    Opening | TiedProbe | CreditProbe => now,
                    Gate => {
                        future_base = now;
                        now
                    }
                    FutureSample(offset, _) | FutureWindow(offset, _) => {
                        future_base + 86_400_000 + offset
                    }
                    Future => now + 86_400_000,
                    Credits | Weekly => now - 1500,
                    _ => now - 250,
                };
                let has = match event {
                    CreditProbe => true,
                    FutureSample(_, flag) => flag,
                    _ => pct % 2 == 0,
                };
                if matches!(event, Probe | Opening | TiedProbe | Gate | FutureWindow(..)) {
                    values[0] = Some(match event {
                        Opening => 30,
                        Gate => 100,
                        FutureWindow(_, pct) => pct,
                        _ => pct,
                    });
                    values[2] = Some(at / 1000 * 1000 + 3_600_000);
                }
                if matches!(
                    event,
                    Probe | Opening | TiedProbe | Weekly | Gate | FutureWindow(..)
                ) {
                    values[1] = Some(if matches!(event, Opening | Gate | FutureWindow(..)) {
                        40
                    } else {
                        100 - pct
                    });
                    values[3] = Some(at / 1000 * 1000 + 86_400_000);
                }
                if !matches!(
                    event,
                    Weekly | Opening | TiedProbe | Gate | FutureWindow(..)
                ) {
                    values[4] = Some(u64::from(has));
                }
                let payload = wham_payload(
                    at,
                    values[0].map(|x| x as f64),
                    values[1].map(|x| x as f64),
                    values[4].map(|_| (has, false)),
                );
                let mut usage = None;
                merge_row(pg, &mut row, |held| {
                    let (disk, saved, answer) = persist_probe_answer_for_test(
                        &store,
                        "vm-test",
                        &payload,
                        at as i64,
                        now as i64,
                        held.as_ref(),
                    );
                    assert!(disk.is_some());
                    usage = Some(answer);
                    Some(saved)
                })
                .await;
                let mut credits = payload.get("credits").cloned();
                if let Some(c) = &mut credits {
                    c["fetched_at"] = json!(at);
                }
                push_persisted_quota_reading(
                    &engine,
                    "vm-test",
                    &usage.unwrap(),
                    credits.as_ref(),
                    at as i64,
                );
                disk_log.push((at, now, false, values));
            }
            RefreshError => {
                let error = Some("oauth_revoked".to_owned());
                let account = vm2_schedcfg::codex::codex_chatgpt_account_session_key(&vm);
                error_owner = account.clone();
                if let Some(store) = pg {
                    crate::wiring::persist_refresh_result(
                        store.clone(),
                        "vm-test".into(),
                        error,
                        iso(now),
                        account,
                    )
                    .await;
                    assert_eq!(
                        store
                            .codex_slot_runtime()
                            .get("vm-test")
                            .await
                            .unwrap()
                            .unwrap()
                            .refresh_error_at,
                        Some(iso(now))
                    );
                } else {
                    // The statement `set_refresh_error` runs, on the in-memory row.
                    let saved = row.get_or_insert_with(Default::default);
                    saved.refresh_error = error;
                    saved.refresh_error_at = Some(iso(now));
                    saved.updated_at = iso(now);
                    if !saved.extra.is_object() {
                        saved.extra = json!({});
                    }
                    saved.extra["codex_refresh_error_account"] = json!(account);
                }
            }
            SwitchBack => {
                let (id, back_log, back_disk_log) = stashed.take().expect("a Switch preceded");
                assert!(
                    !tenure_writes,
                    "the model restores a tenure nothing overwrote"
                );
                previous = vm.clone();
                vm["codex"]["chatgpt_account_id"] = id;
                write_vm(&root, &vm);
                (log, disk_log) = (back_log, back_disk_log);
            }
            Switch | SwitchParked => {
                stashed = matches!(event, Switch).then(|| {
                    (
                        vm["codex"]["chatgpt_account_id"].clone(),
                        log.clone(),
                        disk_log.clone(),
                    )
                });
                tenure_writes = false;
                previous = vm.clone();
                if matches!(event, SwitchParked) {
                    merge_row(pg, &mut row, |held| {
                        let mut old = held.expect("probe wrote the old account");
                        old.email = Some("fake-a@example.invalid".into());
                        old.refresh_error = Some("fake-error".into());
                        old.refresh_error_at = Some(iso(now));
                        old.limited_until_ms = Some((now + 90_000) as i64);
                        old.temp_unschedulable_until_ms = old.limited_until_ms;
                        old.temp_unschedulable_reason = Some("fake-hard-park".into());
                        Some(old)
                    })
                    .await;
                    vm = codex_vm_with_account(&format!("fake-b-{i}"));
                } else {
                    vm["codex"]["chatgpt_account_id"] = json!(format!("fake-b-{i}"));
                }
                write_vm(&root, &vm);
                log.clear();
                disk_log.clear();
            }
            Restart | Promotion | Tick | StandbyBoot => {}
        }
        let passive = matches!(
            event,
            Passive
                | TiedPassive
                | TiedCreditFrame
                | Reset
                | Custom
                | TwoStreams
                | StreamWeekly
                | StreamReset
        );
        tenure_writes |= !matches!(
            event,
            RefreshError
                | Switch
                | SwitchBack
                | SwitchParked
                | OldFrame
                | Restart
                | Promotion
                | Tick
                | StandbyBoot
        );
        log.push((at, now, passive, values));
        let expected = replay(&log);
        let context = format!("seed={seed} step={i} {event:?}");
        if let Some(store) = pg {
            row = store.codex_slot_runtime().get("vm-test").await.unwrap();
        }
        vm = read_vm(&root, "vm-test");
        let persisted = row.as_ref().map(|r| serde_json::to_value(r).unwrap());
        if matches!(event, Tick) {
            // A control-plane read can see just the same-ms probe before the batch commits.
            control_plane_tick(&engine, &vm, None);
            control_plane_tick(&engine, &vm, persisted.as_ref());
            control_plane_tick(&standby, &vm, persisted.as_ref());
        }
        if let Some(saved) = &row {
            let owner = vm2_schedcfg::codex::resolve_codex_account_session_key(&vm);
            let columns = if saved.extra["codex_quota_account"] == owner {
                [
                    saved.used_5h_pct.map(|p| p as u64),
                    saved.used_7d_pct.map(|p| p as u64),
                    saved
                        .reset_5h_at
                        .as_deref()
                        .and_then(scheduler_proto::codex_quota::parse_sample_time_str),
                    saved
                        .reset_7d_at
                        .as_deref()
                        .and_then(scheduler_proto::codex_quota::parse_sample_time_str),
                    saved
                        .credits
                        .as_ref()
                        .and_then(|c| c["has_credits"].as_bool())
                        .map(u64::from),
                ]
            } else {
                [None; 5]
            };
            assert_eq!(columns, expected, "{context} runtime columns");
        } else {
            assert_eq!(expected, [None; 5], "{context} missing row");
        }
        if matches!(event, Restart | Switch | SwitchBack | SwitchParked) {
            let (boot, boot_clock) = boot_codex_engine_from_records(&vm, persisted.as_ref());
            (engine, clock) = (Arc::new(boot), boot_clock);
            clock.set(now);
            seed_scheduler_from_codex_slots(&engine, [(vm.clone(), persisted.clone())], now as i64);
        }
        if matches!(event, Promotion) {
            seed_scheduler_from_codex_slots(
                &standby,
                [(vm.clone(), persisted.clone())],
                now as i64,
            );
            (engine, clock) = (Arc::clone(&standby), Arc::clone(&standby_clock));
        }
        if matches!(
            event,
            Restart | Switch | SwitchBack | SwitchParked | Promotion | StandbyBoot
        ) {
            (standby, standby_clock) = boot_standby(&vm, persisted.as_ref(), now);
        }
        let view =
            vm2_schedcfg::codex::merge_codex_runtime_into_vm(&vm, persisted.as_ref(), now as f64);
        check_view(&view, None, now, expected, &format!("{context} merged VM"));
        // A refresh error shows to the account it was recorded for, and only to it; the usage
        // monitor skips exactly those slots.
        if matches!(event, RefreshError | SwitchBack) {
            let owner = vm2_schedcfg::codex::codex_chatgpt_account_session_key(&vm);
            let shown = view.pointer("/refresh_error").is_some_and(|e| !e.is_null());
            assert_eq!(shown, error_owner == owner, "{context} refresh error owner");
            let mut target = view.clone();
            target["has_refresh"] = json!(true);
            target["proxy"] = json!({"id": "px-local"});
            assert_eq!(
                vm2_oauth::usage_monitor::is_usage_probe_target(&target, false),
                !shown,
                "{context} usage probe target"
            );
        }
        if matches!(event, SwitchParked) || (i > 0 && matches!(events[i - 1], SwitchParked)) {
            control_plane_tick(&engine, &vm, persisted.as_ref());
            assert!(
                live_node(&engine).schedulable,
                "{context} new account parked"
            );
            for path in [
                "/codex/email",
                "/refresh_error",
                "/codex/refresh_error",
                "/codex/refresh_error_at",
                "/codex/extra/codex_limited_until",
                "/temp_unschedulable_until",
                "/temp_unschedulable_reason",
            ] {
                assert!(
                    view.pointer(path).is_none_or(Value::is_null),
                    "{context} leaked {path}"
                );
            }
            if matches!(event, Passive) {
                let saved = row.as_ref().unwrap();
                assert_eq!(
                    saved.extra["codex_quota_account"],
                    vm2_schedcfg::codex::resolve_codex_account_session_key(&vm),
                    "{context} marker"
                );
                assert!(
                    saved
                        .chatgpt_account_id
                        .as_deref()
                        .is_none_or(|id| vm["codex"]["chatgpt_account_id"] == id),
                    "{context} row identity"
                );
                assert!(
                    saved.email.is_none()
                        && saved.refresh_error.is_none()
                        && saved.refresh_error_at.is_none()
                        && saved.limited_until_ms.is_none()
                        && saved.temp_unschedulable_until_ms.is_none()
                        && saved.temp_unschedulable_reason.is_none(),
                    "{context} old metadata in row"
                );
            }
        }
        check_node(&engine, expected, &context);
        let (restart, restart_clock) = boot_codex_engine_from_records(&vm, persisted.as_ref());
        restart_clock.set(now);
        seed_scheduler_from_codex_slots(&restart, [(vm.clone(), persisted.clone())], now as i64);
        check_node(&restart, expected, &format!("{context} restart"));
        seed_scheduler_from_codex_slots(&restart, [(vm.clone(), persisted.clone())], now as i64);
        check_node(&restart, expected, &format!("{context} promotion"));
        assert_eq!(
            gate_reached(&restart),
            gate_reached(&engine),
            "{context} gate"
        );
        if matches!(event, TiedPassive | FutureSample(..)) {
            assert_eq!(
                gate_reached(&restart),
                expected[4] != Some(1),
                "{context} quota gate"
            );
        }
        check_view(
            &vm,
            None,
            now,
            replay(&disk_log),
            &format!("{context} disk"),
        );
        check_view(&vm, persisted.as_ref(), now, expected, &context);
    }
    std::fs::remove_dir_all(root).unwrap();
}

fn check_view(vm: &Value, persisted: Option<&Value>, now: u64, expected: Values, context: &str) {
    let picked = vm2_schedcfg::codex_quota_record::newest_codex_reading(vm, persisted, now);
    let window = |field| match picked.get(field).map(|s| &s.value) {
        Some(FieldValue::Window(w)) => (
            w.used_percent.map(|v| v as u64),
            scheduler_proto::codex_quota::parse_sample_time(&w.absolute_reset()),
        ),
        _ => (None, None),
    };
    let (u5, _) = window(QuotaField::Window5h);
    let (_, r5) = window(QuotaField::Reset5h);
    let (u7, _) = window(QuotaField::Window7d);
    let (_, r7) = window(QuotaField::Reset7d);
    let credits = match picked.get(QuotaField::Credits).map(|s| &s.value) {
        Some(FieldValue::Credits(c)) => c["has_credits"].as_bool().map(u64::from),
        _ => None,
    };
    assert_eq!([u5, u7, r5, r7, credits], expected, "{context} persisted");
}

// The PG fixture and the production test slot both use vm-test.
pub(super) static PG_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) async fn database() -> Option<vm2_store::Store> {
    if std::env::var_os("QUOTA_TEST_DATABASE_URL").is_some() {
        Some(crate::wiring::quota_pg_tests::isolated_store().await)
    } else {
        None
    }
}

/// #4663 review P2-3: three probes sampled a day ahead at writer clocks T, T+1s, T+2s; the third
/// re-sends the first one's stamp. Persistence keeps the node's high-water rule for windows too.
#[tokio::test]
async fn review_future_window() {
    let _guard = PG_SLOT.lock().await;
    run(
        10010,
        &[
            FutureWindow(0, 30),
            FutureWindow(2000, 100),
            FutureWindow(0, 30),
            Restart,
            FutureWindow(0, 30),
            Promotion,
        ],
        database().await.as_ref(),
    )
    .await;
}

/// #4663 review P2-1: a refresh error of an empty row's account, then B's row, a switch to A, A's
/// `oauth_revoked` and the switch back to B (B→A→B).
#[tokio::test]
async fn review_refresh_owner() {
    let _guard = PG_SLOT.lock().await;
    run(
        10009,
        &[
            RefreshError,
            Opening,
            Switch,
            RefreshError,
            SwitchBack,
            Restart,
            Promotion,
        ],
        database().await.as_ref(),
    )
    .await;
}

/// #4663 review P1-2: the standby seeded the probe's spendable credits; the leader then took a
/// same-ms passive "none spendable" frame and committed it. Promotion must agree with a cold start.
#[tokio::test]
async fn review_promotion_credit() {
    let _guard = PG_SLOT.lock().await;
    run(
        10008,
        &[
            Gate,
            CreditProbe,
            StandbyBoot,
            TiedCreditFrame,
            Tick,
            Promotion,
            Restart,
        ],
        database().await.as_ref(),
    )
    .await;
}

/// #4680 review P1-1 (`extra4680_partial`): after the two same-ms streams and the 7d-only frame,
/// the first stream reports only a new 5h reset. Its 5h utilization was not sampled again.
#[tokio::test]
async fn extra4680_partial() {
    let _guard = PG_SLOT.lock().await;
    run(
        10011,
        &[TwoStreams, StreamWeekly, StreamReset, Restart, Promotion],
        database().await.as_ref(),
    )
    .await;
}

/// #4663 review P1-1: a stream's later 7d-only event carries its stale same-ms 5h reading.
#[tokio::test]
async fn review_stream_tie() {
    let _guard = PG_SLOT.lock().await;
    run(
        10007,
        &[TwoStreams, StreamWeekly, Promotion, Restart],
        database().await.as_ref(),
    )
    .await;
}

#[tokio::test]
async fn observe_future() {
    let _guard = PG_SLOT.lock().await;
    run(
        10006,
        &[
            Gate,
            FutureSample(0, true),
            FutureSample(2000, false),
            FutureSample(0, true),
            Restart,
            FutureSample(0, true),
            Promotion,
        ],
        database().await.as_ref(),
    )
    .await;
}

#[tokio::test]
async fn observe_metadata() {
    let _guard = PG_SLOT.lock().await;
    run(
        10005,
        &[Opening, SwitchParked, Passive, Restart, Promotion],
        database().await.as_ref(),
    )
    .await;
}

#[tokio::test]
async fn observe_tie() {
    let _guard = PG_SLOT.lock().await;
    run(
        10004,
        &[Opening, TiedPassive, Tick, TiedProbe, Restart, Promotion],
        database().await.as_ref(),
    )
    .await;
}

#[tokio::test]
async fn late_frame_cannot_replace_the_current_account() {
    run(10001, &[Probe, Switch, Passive, OldFrame, Restart], None).await;
}

#[tokio::test]
async fn reset_only_retains_usage_across_seed() {
    run(10002, &[Passive, Reset, Restart, Promotion], None).await;
}

#[tokio::test]
async fn mixed_custom_frame_keeps_standard_windows() {
    run(10003, &[Passive, Custom, Restart], None).await;
}

/// #4663 review P1-2, the other half: a same-ms seed replaces a held official copy but not a
/// passive frame this node took itself and has not flushed yet.
#[test]
fn seed_tie_keeps_unflushed_local_passive() {
    let (root, store) = temp_vm_store("round5-unflushed");
    let vm = codex_vm_with_account("fake-b");
    write_vm(&root, &vm);
    let (disk, row, _) = persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(CLOCK_T0, Some(100.0), Some(40.0), Some((true, false))),
        CLOCK_T0 as i64,
        CLOCK_T0 as i64,
        None,
    );
    std::fs::remove_dir_all(root).unwrap();
    let (disk, row) = (disk.unwrap(), Some(serde_json::to_value(row).unwrap()));
    let (engine, _) = boot_codex_engine_from_records(&disk, row.as_ref());
    seed_scheduler_from_codex_slots(&engine, [(disk.clone(), row.clone())], CLOCK_T0 as i64);
    assert_eq!(live_spendable(&engine), Some(true));
    push_traffic_headers(&engine, &credits_headers("false", "false"));
    seed_scheduler_from_codex_slots(&engine, [(disk, row)], CLOCK_T0 as i64);
    assert_eq!(live_spendable(&engine), Some(false));
    assert!(gate_reached(&engine));
}

/// The panel's 5h / 7d percentages for `vm` (vm.json merged with `persisted`) with the node's
/// live passive samples overlaid, as the slot list shows them.
pub(super) fn panel_windows(
    engine: &SchedulerEngine,
    vm: &Value,
    persisted: Option<&Value>,
    now: u64,
) -> (Option<f64>, Option<f64>) {
    let mut view = vm2_schedcfg::codex::merge_codex_runtime_into_vm(vm, persisted, now as f64);
    let grant = vm2_schedcfg::codex::quota_grant(&view);
    let samples = engine.codex_panel_samples(NODE_KEY, &grant);
    crate::cp_wire::panel::apply_codex_samples(&mut view, samples, now as f64);
    let pct = |id: &str| {
        view["codex"]["usage"]["windows"]
            .as_array()
            .and_then(|w| w.iter().find(|w| w["id"] == id))
            .and_then(|w| w["used_percent"].as_f64())
    };
    (pct("5h"), pct("7d"))
}

/// #4663 review P2-4: at T a probe wrote (30, 40); a single passive frame of the same T reads
/// (100, 42). Before the batch commits, the panel shows the node's same-ms passive sample like
/// the node gate does; after the commit it shows the committed (100, 42).
#[tokio::test]
async fn literal_single_passive_tie() {
    let _guard = PG_SLOT.lock().await;
    let pg = database().await;
    let pg = pg.as_ref();
    if let Some(store) = pg {
        let _ = store
            .codex_slot_runtime()
            .delete("vm-test")
            .await
            .unwrap()
            .into_parts();
    }
    let (root, store) = temp_vm_store("round5-panel-tie");
    let vm = codex_vm_with_account("fake-a");
    write_vm(&root, &vm);
    let (engine, _) = boot_codex_engine_from_records(&vm, None);
    let mut row: Option<CodexSlotRuntimeRecord> = None;
    let payload = wham_payload(CLOCK_T0, Some(30.0), Some(40.0), None);
    let mut usage = None;
    merge_row(pg, &mut row, |held| {
        let (_, saved, answer) = persist_probe_answer_for_test(
            &store,
            "vm-test",
            &payload,
            CLOCK_T0 as i64,
            CLOCK_T0 as i64,
            held.as_ref(),
        );
        usage = Some(answer);
        Some(saved)
    })
    .await;
    push_persisted_quota_reading(&engine, "vm-test", &usage.unwrap(), None, CLOCK_T0 as i64);
    let headers = codex_rate_limit_headers("100", "42");
    push_traffic_headers(&engine, &headers);
    let mut frame = passive_event(&headers, CLOCK_T0);
    frame.grant.account_key = vm2_schedcfg::codex::resolve_codex_account_session_key(&vm).into();
    let read_row = |row: &Option<CodexSlotRuntimeRecord>| {
        row.as_ref().map(|r| serde_json::to_value(r).unwrap())
    };
    if let Some(store) = pg {
        row = store.codex_slot_runtime().get("vm-test").await.unwrap();
    }
    let vm = read_vm(&root, "vm-test");
    assert_eq!(windows(&engine), (100.0, 42.0), "pending live");
    assert_eq!(
        panel_windows(&engine, &vm, read_row(&row).as_ref(), CLOCK_T0),
        (Some(100.0), Some(42.0)),
        "pending panel"
    );
    flush_test_frames(&engine, pg, &mut row, vec![frame]).await;
    if let Some(store) = pg {
        row = store.codex_slot_runtime().get("vm-test").await.unwrap();
    }
    let saved = row.as_ref().unwrap();
    assert_eq!(
        (saved.used_5h_pct, saved.used_7d_pct),
        (Some(100.0), Some(42.0)),
        "committed row"
    );
    assert_eq!(
        panel_windows(&engine, &vm, read_row(&row).as_ref(), CLOCK_T0),
        (Some(100.0), Some(42.0)),
        "committed panel"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn delayed_probe_can_supply_only_the_missing_reset() {
    let (engine, clock) = boot_codex_engine_with_clock();
    clock.advance_ms(2000);
    push_traffic_headers(
        &engine,
        &header_map(&[
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-used-percent", "100"),
        ]),
    );
    let (usage, _) = refreshed_usage(CLOCK_T0, 30.0, 40.0);
    push_persisted_quota_reading(&engine, "vm-test", &usage, None, CLOCK_T0 as i64);
    assert_eq!(windows(&engine), (100.0, 40.0));
    let snapshot = engine.config_snapshot();
    let state = snapshot.get_node_rt(NODE_KEY).unwrap().inner.lock();
    assert_eq!(state.quota_reset_5h_at_ms, Some(CLOCK_T0 + 3_600_000));
}

#[test]
fn unmarked_disk_windows_are_not_relabelled() {
    let (root, store) = temp_vm_store("round5-unmarked");
    let mut vm = codex_vm_with_account("fake-b");
    vm["codex"]["extra"] = json!({"codex_primary_used_percent":100,"codex_primary_window_minutes":300,
        "codex_usage_updated_at":iso(CLOCK_T0-2000)});
    write_vm(&root, &vm);
    let (disk, _, _) = persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(CLOCK_T0, None, Some(22.0), None),
        CLOCK_T0 as i64,
        CLOCK_T0 as i64,
        None,
    );
    std::fs::remove_dir_all(root).unwrap();
    let vm = disk.unwrap();
    let (engine, _) = boot_codex_engine_from_records(&vm, None);
    seed_scheduler_from_codex_slots(&engine, [(vm, None)], CLOCK_T0 as i64);
    assert_eq!(windows(&engine), (0.0, 22.0));
}

#[test]
fn unmarked_credits_have_no_known_owner() {
    for has in [true, false] {
        let mut vm = codex_vm_with_account("fake-b");
        vm["codex"]["credits"] =
            json!({"has_credits":has,"unlimited":false,"fetched_at":CLOCK_T0.to_string()});
        let (engine, _) = boot_codex_engine_from_records(&vm, None);
        control_plane_tick(&engine, &vm, None);
        assert_eq!(live_spendable(&engine), None);
        let picked = vm2_schedcfg::codex_quota_record::newest_codex_reading(&vm, None, CLOCK_T0);
        assert!(picked.get(QuotaField::Credits).is_none());
    }
}

#[test]
fn no_row_filters_old_account_credits() {
    let mut vm = codex_vm_with_account("fake-b");
    let key =
        vm2_schedcfg::codex::resolve_codex_account_session_key(&codex_vm_with_account("fake-a"));
    vm["codex"]["extra"] = json!({"codex_quota_account":key});
    vm["codex"]["credits"] = json!({"has_credits":true,"unlimited":false,"fetched_at":CLOCK_T0});
    let (engine, _) = boot_codex_engine_from_records(&vm, None);
    push_traffic_headers(&engine, &codex_rate_limit_headers("100", "20"));
    let boot_gate = gate_reached(&engine);
    control_plane_tick(&engine, &vm, None);
    assert!(boot_gate && gate_reached(&engine) && live_spendable(&engine) != Some(true));
}

#[test]
fn stale_mixed_frame_cannot_overwrite_newer_usage() {
    let row = passive_frame_into_row(None, &codex_rate_limit_headers("100", "40"), CLOCK_T0);
    let headers = header_map(&[
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-used-percent", "30"),
        ("x-codex-secondary-window-minutes", "1440"),
        ("x-codex-secondary-used-percent", "20"),
    ]);
    let saved = passive_frame_into_row(Some(row), &headers, CLOCK_T0 - 1000);
    assert_eq!(
        (saved.used_5h_pct, saved.used_7d_pct),
        (Some(100.0), Some(40.0))
    );
}

#[test]
fn first_future_heartbeat_preserves_real_credits() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let mut headers = codex_rate_limit_headers("100", "40");
    headers.extend(credits_headers("false", "false"));
    push_traffic_headers(&engine, &headers);
    clock.advance_ms(1000);
    let mut vm = blank_vm();
    vm["codex"]["credits"] =
        json!({"has_credits":true,"unlimited":false,"fetched_at":CLOCK_T0+86_400_000});
    control_plane_tick(&engine, &vm, None);
    assert_eq!(live_spendable(&engine), Some(false));
    assert!(gate_reached(&engine));
}

#[test]
fn alternating_future_credits_cannot_reopen_gate() {
    let (engine, clock) = boot_codex_engine_with_clock();
    let mut vm = blank_vm();
    push_traffic_headers(&engine, &codex_rate_limit_headers("100", "40"));
    let mut readings = Vec::new();
    for (offset, has) in [(0, true), (2000, false), (0, true)] {
        clock.advance_ms(1000);
        vm["codex"]["credits"] = json!({"has_credits":has,"unlimited":false,"fetched_at":CLOCK_T0 + 86_400_000 + offset});
        control_plane_tick(&engine, &vm, None);
        readings.push(live_spendable(&engine));
    }
    assert_eq!(readings, [Some(true), Some(false), Some(false)]);
}

#[test]
fn late_credits_preserve_limit_error_and_watermark() {
    let (root, store) = temp_vm_store("round5-limit");
    write_vm(&root, &blank_vm());
    let first = passive_frame_into_row(
        None,
        &codex_rate_limit_headers("100", "40"),
        CLOCK_T0 - 2000,
    );
    let limit = extract_codex_runtime_persist_event(
        &scheduler_proto::CodexGrant::default(),
        "vm-test",
        http::StatusCode::TOO_MANY_REQUESTS,
        &http::HeaderMap::new(),
        None,
        CLOCK_T0,
    )
    .unwrap();
    let mut row =
        crate::wiring::apply_codex_runtime_event_to_record(Some(first), &limit, CLOCK_T0).0;
    row.refresh_error = Some("fake-error".into());
    row.refresh_error_at = Some(iso(CLOCK_T0));
    let at = CLOCK_T0 - 1000;
    let (_, saved, _) = persist_probe_answer_for_test(
        &store,
        "vm-test",
        &wham_payload(at, None, None, Some((false, false))),
        at as i64,
        CLOCK_T0 as i64,
        Some(&row),
    );
    std::fs::remove_dir_all(root).unwrap();
    assert!(row.limited_until_ms.is_some());
    assert_eq!(
        (
            saved.updated_at,
            saved.limited_until_ms,
            saved.refresh_error,
            saved.usage_updated_at
        ),
        (
            row.updated_at,
            row.limited_until_ms,
            row.refresh_error,
            row.usage_updated_at
        )
    );
}

#[tokio::test]
async fn deterministic_quota_interleavings() {
    let _guard = PG_SLOT.lock().await;
    let pg = database().await;
    let seeds = std::env::var("CODEX_QUOTA_SEEDS")
        .map(|s| s.parse::<u64>().unwrap())
        .unwrap_or(16);
    for seed in 1..=seeds {
        let mut rng = seed;
        let mut events = Vec::new();
        for _ in 0..4 {
            let mut block = [
                Passive,
                Probe,
                Credits,
                Weekly,
                Reset,
                Custom,
                Limited,
                RefreshError,
                Switch,
                OldFrame,
                Future,
                Restart,
                Promotion,
            ];
            for i in (1..block.len()).rev() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                block.swap(i, (rng % (i + 1) as u64) as usize);
            }
            let split = (rng % (block.len() + 1) as u64) as usize;
            events.extend_from_slice(&block[..split]);
            events.extend([Opening, TiedPassive, Tick, TiedProbe]);
            events.extend([SwitchParked, Passive]);
            events.extend([TwoStreams, StreamWeekly, StreamReset]);
            events.extend([
                Gate,
                FutureSample(0, true),
                FutureSample(2000, false),
                FutureSample(0, true),
                Restart,
                FutureSample(0, true),
                FutureWindow(0, 30),
                FutureWindow(2000, 100),
                FutureWindow(0, 30),
            ]);
            events.extend([CreditProbe, StandbyBoot, TiedCreditFrame, Tick, Promotion]);
            events.extend([Switch, RefreshError, SwitchBack, Restart]);
            events.extend_from_slice(&block[split..]);
        }
        run(seed, &events, pg.as_ref()).await;
    }
}
