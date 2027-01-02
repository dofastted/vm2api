use super::*;

#[test]
fn billing_cache_key_matches_first_seen_sql_rules_and_exact_window_starts() {
    let w = |acc: &str, vm: &str, r5: &str| json!({"account_id": acc, "vm_id": vm, "reset_5h": r5});
    let now = parse_iso("2027-01-15T10:00:30.000Z").unwrap();
    let disjoint = [
        w("acct-1", "vm-1", "2027-01-15T12:00:00.000Z"),
        w("acct-2", "vm-2", "2027-01-15T13:30:00.000Z"),
    ];
    let disjoint_rev = [disjoint[1].clone(), disjoint[0].clone()];
    assert_eq!(cache_key(&disjoint), cache_key(&disjoint_rev));
    assert_eq!(
        cache_key_at(&disjoint, now),
        cache_key_at(&disjoint_rev, now)
    );
    let dup_a = [
        w("acct-1", "vm-1", "2027-01-15T12:00:00.000Z"),
        w("acct-1", "vm-1", "2027-01-15T14:00:00.000Z"),
    ];
    let dup_b = [dup_a[1].clone(), dup_a[0].clone()];
    assert_ne!(cache_key(&dup_a), cache_key(&dup_b));
    assert_ne!(cache_key_at(&dup_a, now), cache_key_at(&dup_b, now));
    let acc_dup_a = [
        w("acct-1", "vm-1", "2027-01-15T12:00:00.000Z"),
        w("acct-1", "vm-2", "2027-01-15T14:00:00.000Z"),
    ];
    let acc_dup_b = [acc_dup_a[1].clone(), acc_dup_a[0].clone()];
    assert_ne!(cache_key(&acc_dup_a), cache_key(&acc_dup_b));
    assert_ne!(cache_key_at(&acc_dup_a, now), cache_key_at(&acc_dup_b, now));
    let past_in_minute = [w("acct-1", "vm-1", "2027-01-15T10:00:10.000Z")];
    let future_in_minute = [w("acct-1", "vm-1", "2027-01-15T10:00:50.000Z")];
    let shifted_1s = [w("acct-1", "vm-1", "2027-01-15T10:00:51.000Z")];
    assert_ne!(
        cache_key_at(&past_in_minute, now),
        cache_key_at(&future_in_minute, now),
        "past reset (window start = r) vs future reset (window start = r - 5h) must not collide"
    );
    assert_ne!(
        cache_key_at(&future_in_minute, now),
        cache_key_at(&shifted_1s, now),
        "exact window start must not be coarsened to a minute"
    );
    let epoch_s = [json!({"account_id": "acct-2", "vm_id": "vm-2", "reset_5h": 1_800_000_000})];
    let iso_s =
        [json!({"account_id": "acct-2", "vm_id": "vm-2", "reset_5h": iso(1_800_000_000_000)})];
    assert_eq!(cache_key_at(&epoch_s, now), cache_key_at(&iso_s, now));
    assert_eq!(cache_key_at(&[], now), "rolling");
}

#[tokio::test]
async fn slot_accounts_cache_respects_bypass_and_generation_after_invalidate() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pool),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    let usage = Arc::new(UsageDeps::new(store));
    let stats = BillingStats::new(usage);
    let calls = Arc::new(AtomicUsize::new(0));
    let current = Arc::new(parking_lot::Mutex::new("acct-a".to_owned()));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Arc::new(parking_lot::Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(parking_lot::Mutex::new(Some(release_rx)));
    {
        let calls = calls.clone();
        let current = current.clone();
        let entered_tx = entered_tx.clone();
        let release_rx = release_rx.clone();
        stats.set_slot_accounts(Arc::new(move || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            let snap = current.lock().clone();
            if n == 3 {
                if let Some(tx) = entered_tx.lock().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().take() {
                    let _ = rx.recv();
                }
            }
            vec![("vm-1".to_owned(), snap)]
        }));
    }
    assert_eq!(
        stats.slot_accounts(1_000, false).await.as_slice(),
        &[("vm-1".to_owned(), "acct-a".to_owned())]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    *current.lock() = "acct-b".to_owned();
    assert_eq!(
        stats.slot_accounts(2_000, true).await.as_slice(),
        &[("vm-1".to_owned(), "acct-b".to_owned())]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        stats.slot_accounts(2_500, false).await.as_slice(),
        &[("vm-1".to_owned(), "acct-b".to_owned())]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    stats.invalidate_slot_bindings();
    let s3 = stats.clone();
    let inflight = tokio::spawn(async move { s3.slot_accounts(3_000, false).await });
    entered_rx.await.expect("scan #3 started");
    *current.lock() = "acct-c".to_owned();
    stats.invalidate_slot_bindings();
    release_tx.send(()).expect("release scan #3");
    let stale_ret = inflight.await.unwrap();
    assert_eq!(
        stale_ret.as_slice(),
        &[("vm-1".to_owned(), "acct-b".to_owned())]
    );
    assert_eq!(
        stats.slot_accounts(3_100, false).await.as_slice(),
        &[("vm-1".to_owned(), "acct-c".to_owned())]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn singleflight_dropped_caller_still_completes_and_clears_inflight() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let opts = gateway_store::PgPoolOptions {
        connect_timeout: std::time::Duration::from_millis(200),
        create_timeout: std::time::Duration::from_millis(200),
        wait_timeout: std::time::Duration::from_millis(200),
        ..Default::default()
    };
    let pool = gateway_store::build_pg_pool_with_options("postgres://127.0.0.1:1/unused", &opts)
        .expect("pool");
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pool),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    let usage = Arc::new(UsageDeps::new(store));
    let stats = BillingStats::new(usage);

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let finished_scan = Arc::new(AtomicBool::new(false));
    let entered_tx = Arc::new(parking_lot::Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(parking_lot::Mutex::new(Some(release_rx)));
    {
        let entered_tx = entered_tx.clone();
        let release_rx = release_rx.clone();
        let finished_scan = finished_scan.clone();
        stats.set_slot_accounts(Arc::new(move || {
            if let Some(tx) = entered_tx.lock().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().take() {
                let _ = rx.recv();
            }
            finished_scan.store(true, Ordering::SeqCst);
            vec![("vm-1".to_owned(), "acct-a".to_owned())]
        }));
    }

    let caller = {
        let stats = stats.clone();
        tokio::spawn(async move {
            let _ = stats
                .singleflight(
                    "dropped-key",
                    Arc::new(Vec::new()),
                    1_000,
                    false,
                    SlotFold::Slots,
                )
                .await;
        })
    };
    entered_rx.await.expect("singleflight entered compute_with");
    assert!(stats.inflight.lock().contains_key("dropped-key"));
    caller.abort();
    let _ = caller.await;

    release_tx.send(()).expect("release slot_accounts");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while stats.inflight.lock().contains_key("dropped-key") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "dropped singleflight caller left orphaned entry frozen in BillingStats::inflight"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(finished_scan.load(Ordering::SeqCst));
}

#[test]
fn lifetime_accounts_merge_archive_and_all_retained_token_buckets_by_recorded_identity() {
    let keys = [
        "claude-account",
        "openai:codex-account",
        "env-01",
        "gemini:slot:env-01",
        "gemini:credential",
    ];
    let archive = keys.map(|key| json!({"account_id": key, "total_cost": 4, "total_tokens": 40}));
    let mut retained = keys
        .map(|key| {
            json!({
                "account_id": "vm-01", "vm_id": "vm-01", "lifetime_account_id": key,
                "all_requests": 1, "all_total_cost": 2.5,
                "all_input_tokens": 15, "all_output_tokens": 5,
                "all_cache_read_tokens": 30, "all_cache_creation_tokens": 10,
            })
        })
        .to_vec();
    retained.push(json!({"account_id": "vm-01", "vm_id": "vm-01", "all_total_cost": 99}));
    let result = assemble(
        Assemble {
            windows: &[],
            now: 0,
            today_start: "",
            five_h_start: "",
            seven_d_start: "",
            lifetime_rows: archive.to_vec(),
            coverage: None,
        },
        unpack(&retained, false, false),
        HashMap::new(),
    );
    assert_eq!(
        result["lifetime_accounts"],
        json!(keys.map(|key| json!({
            "account_id": key, "total_cost": 6.5, "total_tokens": 100,
        })))
    );
}
