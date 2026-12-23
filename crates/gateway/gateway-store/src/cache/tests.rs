use super::*;

#[test]
fn extract_prefixes_and_epoch_tag_match_node_format() {
    assert!(
        ALL_CACHE_PREFIXES.contains(&"quota:"),
        "ALL_CACHE_PREFIXES must include quota: for reconnect invalidation parity"
    );
    let prefixes =
        GatewayCache::extract_key_prefixes("apikey:auth:deadbeef", &["apikey:", "apikey:auth:"]);
    assert_eq!(prefixes, vec!["apikey:", "apikey:auth:"]);

    let cache = GatewayCache::new(GatewayCacheConfig::default());
    assert_eq!(cache.compute_epoch_tag_local("apikey:auth:abc", &[]), "");
    cache.invalidate_prefixes(&["apikey:".to_string()], Some("test"));
    let tag = cache.compute_epoch_tag_local("apikey:auth:abc", &[]);
    // sha1("apikey:=1")[..10]
    let expected = &sha1_hex(b"apikey:=1")[..10];
    assert_eq!(tag, expected);
}

#[test]
fn remote_invalidation_ignores_self_origin_and_updates_epochs() {
    let cache = GatewayCache::new(GatewayCacheConfig::default());
    cache.set_l1_raw(
        "apikey:auth:abc",
        "{\"id\":\"k1\"}".to_string(),
        Duration::from_secs(60),
    );
    cache.set_neg_cached("badhash", Duration::from_secs(60));

    // Self-origin message must be ignored.
    let self_msg = serde_json::json!({
        "origin": cache.instance_id(),
        "prefixes": ["apikey:"],
        "keys": ["apikey:auth:abc"],
        "epochs": {"apikey:": 9},
    })
    .to_string();
    assert_eq!(cache.apply_remote_invalidation(&self_msg), 0);
    assert!(cache.get_l1_raw("apikey:auth:abc").is_some());

    // Remote message must clear L1, clear neg cache, and sync epoch.
    let remote_msg = serde_json::json!({
        "origin": "node-peer-1",
        "prefixes": ["apikey:"],
        "keys": ["apikey:auth:abc"],
        "epochs": {"apikey:": 4},
    })
    .to_string();
    assert!(cache.apply_remote_invalidation(&remote_msg) >= 1);
    assert!(cache.get_l1_raw("apikey:auth:abc").is_none());
    assert!(!cache.is_neg_cached("badhash"));
    let expected_tag = &sha1_hex(b"apikey:=4")[..10];
    assert_eq!(
        cache.compute_epoch_tag_local("apikey:auth:abc", &[]),
        expected_tag
    );
}

#[test]
fn circuit_breaker_opens_on_threshold_and_closes_on_success() {
    let cache = GatewayCache::new(GatewayCacheConfig {
        circuit_failure_threshold: 3,
        circuit_cooldowns_ms: vec![50, 100, 200],
        ..GatewayCacheConfig::default()
    });
    assert!(!cache.is_redis_circuit_open());
    cache.record_l2_error();
    cache.record_l2_error();
    assert!(!cache.is_redis_circuit_open());
    cache.record_l2_error();
    assert!(cache.is_redis_circuit_open());
    assert!(cache.redis_connection().is_none());
    assert_eq!(cache.l2_error_count(), 3);

    cache.record_l2_success();
    assert!(!cache.is_redis_circuit_open());
}

#[test]
fn p1_recovery_invalidates_only_the_redis_slot_that_owns_l1() {
    for dedicated in [false, true] {
        let cache = GatewayCache::new(GatewayCacheConfig {
            redis_url: Some("redis://localhost:6379/0".into()),
            redis_state_url: dedicated.then(|| "redis://localhost:6379/1".into()),
            circuit_failure_threshold: 1,
            circuit_cooldowns_ms: vec![60_000],
            ..GatewayCacheConfig::default()
        });
        cache.set_l1_raw("entity:user:a", "v1".into(), Duration::from_secs(60));
        cache.set_neg_cached("absent", Duration::from_secs(60));
        let before = cache.invalidate_epoch();
        cache.record_state_l2_error();
        assert!(cache.is_state_redis_circuit_open());
        assert_eq!(cache.is_redis_circuit_open(), !dedicated);
        cache.record_state_l2_success();
        cache.record_state_l2_success();
        let stats = cache.metrics_snapshot(false);
        if dedicated {
            assert_eq!(stats["l2_redis_state"]["recoveries"], 1);
            assert_eq!(stats["l2_redis"]["recoveries"], 0);
            assert_eq!(cache.invalidate_epoch(), before);
            assert!(cache.get_l1_raw("entity:user:a").is_some());
            assert!(cache.is_neg_cached("absent"));
            cache.record_l2_error();
            cache.record_l2_success();
        }
        assert_eq!(cache.metrics_snapshot(false)["l2_redis"]["recoveries"], 1);
        assert!(cache.invalidate_epoch() > before);
        assert!(cache.get_l1_raw("entity:user:a").is_none());
        assert!(!cache.is_neg_cached("absent"));
    }
}

#[tokio::test]
async fn p1_logical_operations_are_distinct_even_with_a_shared_circuit() {
    let cache = GatewayCache::new(GatewayCacheConfig::default());
    assert_eq!(cache.metrics_snapshot(true)["mode"], "l1+pg_notify");
    assert!(cache.redis_connection().is_none());
    assert!(cache.state_redis_connection().is_none());
    assert_eq!(cache.redis_op(async { Ok(5) }).await, Some(5));
    let failure = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
    assert_eq!(
        cache
            .state_redis_op::<(), _>(async { Err(failure.into()) })
            .await,
        None
    );
    let stats = cache.metrics_snapshot(false);
    assert_eq!(stats["mode"], "l1");
    assert_eq!(stats["redis_operations"]["cache"]["attempts"], 1);
    assert_eq!(stats["redis_operations"]["cache"]["errors"], 0);
    assert_eq!(stats["redis_operations"]["state"]["attempts"], 1);
    assert_eq!(stats["redis_operations"]["state"]["errors"], 1);
}

#[test]
fn dual_redis_aliases_when_state_unset_or_equivalent_and_isolates_circuits_when_distinct() {
    // 1. Unset / empty / equivalent state URL -> zero separate slot, shared circuit breaker.
    let unset = GatewayCache::new(GatewayCacheConfig {
        redis_url: Some("redis://127.0.0.1:6379/0".to_string()),
        redis_state_url: None,
        circuit_failure_threshold: 2,
        ..GatewayCacheConfig::default()
    });
    assert!(!unset.has_separate_state_redis());
    assert_eq!(
        unset.configured_state_redis_url().as_deref(),
        Some("redis://127.0.0.1:6379/0")
    );
    unset.record_l2_error();
    unset.record_l2_error();
    assert!(unset.is_redis_circuit_open());
    assert!(unset.is_state_redis_circuit_open());

    let equiv = GatewayCache::new(GatewayCacheConfig {
        redis_url: Some("redis://127.0.0.1:6379".to_string()),
        redis_state_url: Some("redis://127.0.0.1:6379/0".to_string()),
        ..GatewayCacheConfig::default()
    });
    assert!(!equiv.has_separate_state_redis());

    let empty_state = GatewayCache::new(GatewayCacheConfig {
        redis_url: Some("redis://127.0.0.1:6379".to_string()),
        redis_state_url: Some("   ".to_string()),
        ..GatewayCacheConfig::default()
    });
    assert!(!empty_state.has_separate_state_redis());

    // 2. Distinct port or DB index -> separate state slot with independent circuit breaker.
    let split_db = GatewayCache::new(GatewayCacheConfig {
        redis_url: Some("redis://127.0.0.1:6379/0".to_string()),
        redis_state_url: Some("redis://127.0.0.1:6379/1".to_string()),
        ..GatewayCacheConfig::default()
    });
    assert!(split_db.has_separate_state_redis());

    let split = GatewayCache::new(GatewayCacheConfig {
        redis_url: Some("redis://127.0.0.1:6379/0".to_string()),
        redis_state_url: Some("redis://127.0.0.1:6380/0".to_string()),
        circuit_failure_threshold: 2,
        circuit_cooldowns_ms: vec![1_000],
        ..GatewayCacheConfig::default()
    });
    assert!(split.has_separate_state_redis());
    split.record_l2_error();
    split.record_l2_error();
    assert!(split.is_redis_circuit_open());
    assert!(
        !split.is_state_redis_circuit_open(),
        "cache circuit trip must not open dedicated state circuit"
    );
    assert_eq!(split.l2_error_count(), 2);
    assert_eq!(split.state_l2_error_count(), 0);

    split.record_l2_success();
    split.record_state_l2_error();
    split.record_state_l2_error();
    assert!(!split.is_redis_circuit_open());
    assert!(split.is_state_redis_circuit_open());
    assert_eq!(split.state_l2_error_count(), 2);
    split.record_state_l2_success();
    assert!(!split.is_state_redis_circuit_open());

    // 3. State-only URL without primary cache URL -> cache unconfigured, state configured.
    let state_only = GatewayCache::new(GatewayCacheConfig {
        redis_url: None,
        redis_state_url: Some("redis://127.0.0.1:6380/0".to_string()),
        ..GatewayCacheConfig::default()
    });
    assert!(!state_only.is_redis_configured());
    assert!(state_only.is_state_redis_configured());
    assert!(state_only.has_separate_state_redis());
}

#[tokio::test]
async fn rediss_url_equivalence_and_rustls_client_hello_handshake() {
    assert!(redis_urls_equivalent(
        "rediss://:s3cr3t@Redis.Example.COM:6380/0",
        "rediss://:s3cr3t@redis.example.com:6380/0"
    ));
    assert!(!redis_urls_equivalent(
        "rediss://:s3cr3t@redis.example.com:6380/0",
        "rediss://:s3cr3t@redis.example.com:6380/0#insecure"
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut prefix = [0u8; 3];
        sock.read_exact(&mut prefix).await.unwrap();
        prefix
    });

    let client = redis::Client::open(format!("rediss://127.0.0.1:{port}/0"))
        .expect("build rediss rustls client");
    let conn_res = tokio::time::timeout(
        Duration::from_secs(2),
        client.get_multiplexed_async_connection(),
    )
    .await;
    // Peer closes after reading ClientHello so connection must fail, NOT silently downgrade to plaintext
    assert!(!matches!(conn_res, Ok(Ok(_))));
    let prefix = server_task.await.unwrap();
    // TLS record layer: ContentType=Handshake(0x16), LegacyVersion=TLS1.0+(0x03)
    assert_eq!(prefix[0], 0x16, "rediss:// must initiate TLS ClientHello");
    assert_eq!(
        prefix[1], 0x03,
        "rediss:// TLS record major version must be 0x03"
    );
}

#[tokio::test]
async fn l1_invalidation_gate_blocks_stale_backfill_and_re_evicts_after_del() {
    let cache = GatewayCache::new(GatewayCacheConfig::default());
    cache.set_l1(
        "apikey:auth:h1",
        &"stale".to_string(),
        Duration::from_secs(30),
    );

    // 1. Holding `l1_invalidation_gate` during simulated remote invalidation serializes with backfill.
    let ep_before = cache.invalidate_epoch();
    let remote_msg = serde_json::json!({
        "origin": "peer-worker",
        "keys": ["apikey:auth:h1"],
        "prefixes": [],
        "epochs": {},
        "bypass_l2_keys": ["apikey:auth:h1"],
    })
    .to_string();
    assert!(cache.apply_remote_invalidation(&remote_msg) >= 1);
    assert!(cache.get_l1::<String>("apikey:auth:h1").is_none());
    // Simulated stale writer attempting `set_checked_if_epoch` with old epoch MUST NOT repopulate L1.
    assert!(
        !cache
            .set_checked_if_epoch(
                "apikey:auth:h1",
                &"stale-after-remote".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &[],
                ep_before,
            )
            .await
    );
    assert!(cache.get_l1::<String>("apikey:auth:h1").is_none());

    // 2. `invalidate_key_checked` re-evicts L1 cleanly.
    cache.set_l1(
        "apikey:auth:h1",
        &"stale-again".to_string(),
        Duration::from_secs(30),
    );
    assert!(cache.invalidate_key_checked("apikey:auth:h1", &[]).await);
    assert!(cache.get_l1::<String>("apikey:auth:h1").is_none());
}

#[test]
fn bounded_key_write_seq_tracks_overflow_and_compacts_hot_keys() {
    let mut tracker = BoundedKeyWriteSeq::new(64);
    let snap_absent = tracker.snapshot("dash:absent");
    assert!(tracker.is_unchanged("dash:absent", snap_absent.0, snap_absent.1));

    // Repeated writes to one hot key must compact tombstones and stay bounded.
    for _ in 0..500 {
        tracker.record("dash:hot");
    }
    assert!(tracker.entries.len() <= 64);
    assert!(tracker.order.len() <= 128);
    assert!(tracker.is_unchanged("dash:absent", snap_absent.0, snap_absent.1));

    // Recording a write to `dash:absent` and overflowing >64 distinct keys updates evicted_watermark.
    let snap_before = tracker.snapshot("dash:target");
    tracker.record("dash:target");
    assert!(!tracker.is_unchanged("dash:target", snap_before.0, snap_before.1));
    for i in 0..80 {
        tracker.record(&format!("dash:evict:{i}"));
    }
    assert!(tracker.entries.len() <= 64);
    assert!(
        !tracker.is_unchanged("dash:target", snap_before.0, snap_before.1),
        "evicted write must still fail closed via evicted_watermark"
    );
}

#[test]
fn get_l1_reentrant_deserialize_does_not_deadlock() {
    use serde::de;
    use std::cell::RefCell;

    thread_local! {
        static REENTRANT_CACHE: RefCell<Option<Arc<GatewayCache>>> = const { RefCell::new(None) };
    }

    #[derive(Debug, PartialEq)]
    struct ReentrantVal(String);

    impl<'de> serde::Deserialize<'de> for ReentrantVal {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let s = String::deserialize(deserializer).map_err(de::Error::custom)?;
            REENTRANT_CACHE.with(|slot| {
                if let Some(cache) = slot.borrow().as_ref() {
                    cache.set_l1(
                        "dash:reentrant_side",
                        &"ok".to_string(),
                        Duration::from_secs(30),
                    );
                }
            });
            Ok(Self(s))
        }
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    cache.set_l1(
        "dash:reentrant_key",
        &"hello".to_string(),
        Duration::from_secs(30),
    );
    REENTRANT_CACHE.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&cache)));

    let got = cache.get_l1_or_snapshot_write_seq::<ReentrantVal>("dash:reentrant_key");
    REENTRANT_CACHE.with(|slot| *slot.borrow_mut() = None);

    assert_eq!(got, Ok(ReentrantVal("hello".to_string())));
    assert_eq!(
        cache.get_l1::<String>("dash:reentrant_side").as_deref(),
        Some("ok")
    );
}

#[test]
fn active_set_owner_guard_drop_records_write_seq_and_clears_owner() {
    let owners = DashMap::new();
    let counts = DashMap::new();
    let key_write_seq = Mutex::new(BoundedKeyWriteSeq::new(64));
    owners.insert("dash:guard_key".to_string(), 42);
    counts.insert("dash:guard_key".to_string(), 1);
    let snap = key_write_seq.lock().snapshot("dash:guard_key");

    {
        let _guard = ActiveSetOwnerGuard {
            owners: &owners,
            counts: &counts,
            key_write_seq: &key_write_seq,
            key: "dash:guard_key".to_string(),
            seq: 42,
            counted: true,
        };
    }

    assert!(owners.is_empty());
    assert!(counts.is_empty());
    assert!(
        !key_write_seq
            .lock()
            .is_unchanged("dash:guard_key", snap.0, snap.1)
    );
}

#[tokio::test]
async fn redis_set_if_gen_rejects_stale_backfill_after_invalidate() {
    let Some(redis_url) = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let prefix = format!("vm2test:gen:{}:", uuid::Uuid::new_v4().simple());
    let cfg = GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: prefix,
        ..GatewayCacheConfig::default()
    };
    let cache = GatewayCache::connect(cfg).await;
    let key = "apikey:auth:gen_race_1";
    let gen_before = cache.read_key_gen(key).await;
    assert!(gen_before.is_some());
    let ver_before = cache
        .read_key_version(key, &["apikey:", "apikey:auth:"])
        .await;
    assert!(ver_before.is_some());
    let ep_before = cache.invalidate_epoch();

    // 1. Exact-key invalidation bumps key gen and rejects stale backfill.
    assert!(cache.invalidate_key_checked(key, &[]).await);
    assert_ne!(cache.read_key_gen(key).await, gen_before);

    let outcome = cache
        .set_checked_if_epoch_and_gen(
            key,
            &"stale-db-value".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            ep_before,
            ver_before.as_ref(),
        )
        .await;
    assert_eq!(outcome, CheckedSetOutcome::StaleGeneration);
    assert!(cache.get_l1::<String>(key).is_none());
    assert!(
        cache
            .get::<String>(key, &[], Duration::from_secs(30))
            .await
            .is_none()
    );

    // 2. Prefix invalidation bumps prefix epoch and rejects stale backfill even via peer worker.
    let key2 = "apikey:auth:gen_race_2";
    let ver2_before = cache
        .read_key_version(key2, &["apikey:", "apikey:auth:"])
        .await;
    assert!(ver2_before.is_some());
    let ep2_before = cache.invalidate_epoch();
    let (_removed, l2_ok) = cache
        .invalidate_prefixes_async_checked(&["apikey:".to_string()], Some("prefix_race_test"))
        .await;
    assert!(l2_ok);
    let outcome2 = cache
        .set_checked_if_epoch_and_gen(
            key2,
            &"stale-prefix-db-value".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            ep2_before,
            ver2_before.as_ref(),
        )
        .await;
    assert_eq!(outcome2, CheckedSetOutcome::StaleGeneration);
    assert!(
        cache
            .get::<String>(key2, &["apikey:", "apikey:auth:"], Duration::from_secs(30))
            .await
            .is_none()
    );

    // 3. Stale-epoch invalidate Lua aborts (-1) and preserves current-epoch Redis entry;
    // invalidate_key_checked refreshes epochs via read_key_version so stale local epochs cannot miss current entry.
    let key3 = "apikey:auth:gen_race_3";
    let stale_ver3 = cache
        .read_key_version(key3, &["apikey:", "apikey:auth:"])
        .await
        .expect("stale_ver3");
    let (_rm3, bump_ok3) = cache
        .invalidate_prefixes_async_checked(&["apikey:".to_string()], Some("bump_for_key3"))
        .await;
    assert!(bump_ok3);
    let cur_ver3 = cache
        .read_key_version(key3, &["apikey:", "apikey:auth:"])
        .await
        .expect("cur_ver3");
    let ep3 = cache.invalidate_epoch();
    let wrote3 = cache
        .set_checked_if_epoch_and_gen(
            key3,
            &"fresh-epoch-value".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            ep3,
            Some(&cur_ver3),
        )
        .await;
    assert_eq!(wrote3, CheckedSetOutcome::Written);

    // Attempt INVALIDATE_KEY_WITH_GEN_LUA with stale expected epochs -> must return -1 and preserve cur_ver3.rkey.
    let mut raw_conn = cache.redis_connection().expect("redis conn");
    let script = invalidate_key_with_gen_script();
    let mut inv = script.key(cache.gen_redis_key(key3));
    inv.key(&cur_ver3.rkey);
    for ek in &stale_ver3.version_keys[1..] {
        inv.key(ek);
    }
    inv.arg(KEY_GEN_TTL_MS).arg(1usize);
    for ee in &stale_ver3.expected_versions[1..] {
        inv.arg(ee);
    }
    let lua_res: i64 = inv.invoke_async(&mut raw_conn).await.expect("lua eval");
    assert_eq!(lua_res, -1, "stale-epoch invalidate must abort with -1");
    assert_eq!(
        cache
            .get::<String>(key3, &["apikey:", "apikey:auth:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("fresh-epoch-value"),
        "current-epoch entry must remain intact after aborted stale-epoch invalidate"
    );

    // Even if local cache.epochs lags behind Redis (epoch=0), invalidate_key_checked refreshes via read_key_version and deletes current-epoch key.
    cache.epochs.clear();
    assert!(
        cache
            .invalidate_key_checked(key3, &["apikey:", "apikey:auth:"])
            .await
    );
    assert!(
        cache
            .get::<String>(key3, &["apikey:", "apikey:auth:"], Duration::from_secs(30))
            .await
            .is_none()
    );

    // 4a. Delayed MGET across epochless remote invalidation preserves `synced_at == None`.
    let _seed_ver = cache
        .read_key_version("apikey:auth:mono_seed", &["apikey:", "apikey:auth:"])
        .await
        .expect("mono_seed");
    assert!(
        cache
            .epochs
            .get("apikey:")
            .and_then(|e| e.synced_at)
            .is_some()
    );
    let cache_ref = &cache;
    let _ep_delay = cache_ref
        .read_key_version_with_hook(
            "apikey:auth:mono_delay_ep",
            &["apikey:", "apikey:auth:"],
            || async {
                let _ = cache_ref
                    .apply_remote_invalidation(r#"{"origin":"peer-r13a","prefixes":["apikey:"]}"#);
            },
        )
        .await
        .expect("mono_delay_ep");
    assert!(
        cache_ref
            .epochs
            .get("apikey:")
            .and_then(|e| e.synced_at)
            .is_none(),
        "delayed MGET across epochless remote invalidation must keep synced_at == None"
    );

    // 4b. Delayed MGET across remote invalidation with higher epoch does not roll back `cache.epochs` or peer `synced_at`.
    let mut peer_synced_at: Option<Instant> = None;
    let mono_ver = cache_ref
        .read_key_version_with_hook("apikey:auth:mono_1", &["apikey:", "apikey:auth:"], || {
            let ps = &mut peer_synced_at;
            async move {
                cache_ref.apply_remote_invalidation(
                    r#"{"origin":"peer-r13b","prefixes":["apikey:"],"epochs":{"apikey:":99}}"#,
                );
                *ps = cache_ref.epochs.get("apikey:").and_then(|e| e.synced_at);
            }
        })
        .await
        .expect("mono_ver");
    assert!(peer_synced_at.is_some());
    let apikey_idx = mono_ver
        .version_keys
        .iter()
        .position(|k| k == &cache.epoch_redis_key("apikey:"))
        .expect("apikey epoch key present");
    let live_ep: u64 = mono_ver.expected_versions[apikey_idx].parse().unwrap();
    assert!(live_ep < 99, "MGET must capture live Redis epoch (< 99)");
    assert_eq!(
        cache.epochs.get("apikey:").map(|e| (
            e.confirmed_epoch,
            e.speculative_epoch,
            e.pending_redis_bump
        )),
        Some((99, None, false)),
        "read_key_version must not roll back a higher confirmed epoch"
    );
    assert_eq!(
        cache.epochs.get("apikey:").and_then(|e| e.synced_at),
        peer_synced_at,
        "delayed MGET must preserve peer-installed synced_at untouched"
    );
    cache.epochs.remove("apikey:");

    // 4c. Speculative offline prefix bump reconciles to live Redis epoch after recovery.
    let spec_key = "apikey:auth:spec_rec_rust";
    let spec_ver = cache
        .read_key_version(spec_key, &["apikey:", "apikey:auth:"])
        .await
        .expect("spec_ver");
    let live_ep_before = cache
        .epochs
        .get("apikey:")
        .map(|e| e.confirmed_epoch)
        .unwrap_or(0);
    assert_eq!(
        cache
            .set_checked_if_epoch_and_gen(
                spec_key,
                &"live-epoch-val".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                cache.invalidate_epoch(),
                Some(&spec_ver),
            )
            .await,
        CheckedSetOutcome::Written
    );
    cache.invalidate_prefixes(&["apikey:".to_string()], Some("offline_spec_test"));
    assert_eq!(
        cache.epochs.get("apikey:").map(|e| (
            e.confirmed_epoch,
            e.speculative_epoch,
            e.pending_redis_bump,
            e.synced_at.is_none()
        )),
        Some((live_ep_before, Some(live_ep_before + 1), false, true)),
        "local-only prefix bump must keep confirmed_epoch and store speculative_epoch with synced_at == None"
    );
    // 4d. Delayed peer notification cannot roll back confirmed_epoch while speculative bump is active.
    let _ = cache.apply_remote_invalidation(
        r#"{"origin":"late-peer-r14","prefixes":["apikey:"],"epochs":{"apikey:":1}}"#,
    );
    assert_eq!(
        cache.epochs.get("apikey:").map(|e| e.confirmed_epoch),
        Some(live_ep_before),
        "delayed epoch 1 must never overwrite previously confirmed epoch"
    );
    assert_eq!(
        cache
            .get::<String>(
                spec_key,
                &["apikey:", "apikey:auth:"],
                Duration::from_secs(30)
            )
            .await
            .as_deref(),
        Some("live-epoch-val"),
        "post-recovery lookup must reconcile speculative epoch to live Redis epoch and hit L2"
    );
    assert_eq!(
        cache
            .epochs
            .get("apikey:")
            .map(|e| (e.confirmed_epoch, e.speculative_epoch)),
        Some((live_ep_before, None))
    );

    // 5. Guarded set never publishes unverified entry into L1 when Redis rejects or is unavailable.
    let guard_key = "apikey:auth:guard_l1_only_after_ok";
    let none_outcome = cache
        .set_checked_if_epoch_and_gen(
            guard_key,
            &"unverified-none".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            cache.invalidate_epoch(),
            None,
        )
        .await;
    assert_eq!(none_outcome, CheckedSetOutcome::RedisUnavailable);
    assert!(cache.get_l1::<String>(guard_key).is_none());

    let stale_outcome = cache
        .set_checked_if_epoch_and_gen(
            key3,
            &"unverified-stale".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            cache.invalidate_epoch(),
            Some(&stale_ver3),
        )
        .await;
    assert_eq!(stale_outcome, CheckedSetOutcome::StaleGeneration);
    assert!(cache.get_l1::<String>(key3).is_none());

    // 5b. Guarded set keeps L1 empty while SET_IF_GEN_LUA is pending, rejects before_eval invalidation with StaleGeneration,
    // and fences after_eval failed-DEL bypass_l2_keys via persistent pending_key_invalidations.
    let pend_hook_key = "apikey:auth:pend_hook_k";
    let pend_hook_ver = cache
        .read_key_version(pend_hook_key, &["apikey:", "apikey:auth:"])
        .await
        .expect("pend_hook_ver");
    let pend_hook_ep = cache.invalidate_epoch();
    let peer_inv_5b = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: cache.key_prefix.clone(),
        ..GatewayCacheConfig::default()
    })
    .await;
    let pend_before_outcome = cache_ref
        .set_checked_if_epoch_and_gen_with_hook(
            pend_hook_key,
            &"should-not-stick-before".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            pend_hook_ep,
            Some(&pend_hook_ver),
            || async {
                assert!(
                    cache_ref.get_l1::<String>(pend_hook_key).is_none(),
                    "L1 must stay empty before Redis SET_IF_GEN_LUA runs"
                );
                assert!(
                    peer_inv_5b
                        .invalidate_key_checked(pend_hook_key, &["apikey:", "apikey:auth:"])
                        .await
                );
            },
            || async {},
        )
        .await;
    assert_eq!(pend_before_outcome, CheckedSetOutcome::StaleGeneration);
    assert!(cache.get_l1::<String>(pend_hook_key).is_none());
    let no_stick_l2: Option<String> = redis::cmd("GET")
        .arg(&pend_hook_ver.rkey)
        .query_async(&mut raw_conn)
        .await
        .expect("raw get pend_hook_ver");
    assert!(no_stick_l2.is_none());

    let pend_hook_ver2 = cache
        .read_key_version(pend_hook_key, &["apikey:", "apikey:auth:"])
        .await
        .expect("pend_hook_ver2");
    let pend_hook_ep2 = cache.invalidate_epoch();
    let pend_outcome = cache_ref
        .set_checked_if_epoch_and_gen_with_hook(
            pend_hook_key,
            &"should-not-stick".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            pend_hook_ep2,
            Some(&pend_hook_ver2),
            || async {},
            || async {
                cache_ref.apply_remote_invalidation(
                    r#"{"origin":"peer-r13c","keys":["apikey:auth:pend_hook_k"],"bypass_l2_keys":["apikey:auth:pend_hook_k"]}"#,
                );
            },
        )
        .await;
    assert_eq!(pend_outcome, CheckedSetOutcome::StaleGeneration);
    assert!(cache.get_l1::<String>(pend_hook_key).is_none());
    cache.l2_skip_keys_until.remove(pend_hook_key);
    assert!(
        cache
            .get::<String>(
                pend_hook_key,
                &["apikey:", "apikey:auth:"],
                Duration::from_secs(30)
            )
            .await
            .is_none()
    );
    let cleaned_l2: Option<String> = redis::cmd("GET")
        .arg(&pend_hook_ver2.rkey)
        .query_async(&mut raw_conn)
        .await
        .expect("raw get pend_hook_ver2");
    assert!(
        cleaned_l2.is_none(),
        "post-EVAL bypass_l2_keys must flush pending_key_invalidations and clean L2 entry"
    );

    // 6. Real Redis -1 retry success (1 mismatch -> attempt 2 succeeds) & 3-attempt exhaustion.
    let retry_ok_key = "apikey:auth:hook_retry_ok";
    let ep_key_name = cache.epoch_redis_key("apikey:");
    let mut hook_attempts_a = 0usize;
    let retry_res = cache
        .invalidate_key_checked_with_hook(retry_ok_key, &["apikey:", "apikey:auth:"], |attempt| {
            hook_attempts_a += 1;
            let ep_k = ep_key_name.clone();
            async move {
                if attempt == 0 {
                    if let Some(mut c) = cache_ref.redis_connection() {
                        let _: i64 = redis::cmd("INCR")
                            .arg(&ep_k)
                            .query_async(&mut c)
                            .await
                            .expect("incr on attempt 0");
                    }
                    if let Some(new_ver) = cache_ref
                        .read_key_version(retry_ok_key, &["apikey:", "apikey:auth:"])
                        .await
                    {
                        if let Some(mut c2) = cache_ref.redis_connection() {
                            let _: () = redis::cmd("SET")
                                .arg(&new_ver.rkey)
                                .arg("\"new-epoch-stale\"")
                                .arg("PX")
                                .arg(30_000u64)
                                .query_async(&mut c2)
                                .await
                                .expect("seed new-epoch entry");
                        }
                    }
                }
            }
        })
        .await;
    assert!(
        retry_res,
        "invalidate must recover after a single -1 mismatch"
    );
    assert_eq!(hook_attempts_a, 2);
    assert!(
        cache
            .get::<String>(
                retry_ok_key,
                &["apikey:", "apikey:auth:"],
                Duration::from_secs(30)
            )
            .await
            .is_none(),
        "retry attempt 2 must delete the new-epoch Redis entry"
    );

    let exhaust_key = "apikey:auth:hook_retry_exhaust";
    let exhaust_ver = cache
        .read_key_version(exhaust_key, &["apikey:", "apikey:auth:"])
        .await
        .expect("exhaust_ver");
    assert_eq!(
        cache
            .set_checked_if_epoch_and_gen(
                exhaust_key,
                &"keep-on-exhaust".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["apikey:", "apikey:auth:"],
                cache.invalidate_epoch(),
                Some(&exhaust_ver),
            )
            .await,
        CheckedSetOutcome::Written
    );
    let mut hook_attempts_b = 0usize;
    let exhaust_res = cache
        .invalidate_key_checked_with_hook(exhaust_key, &["apikey:", "apikey:auth:"], |_attempt| {
            hook_attempts_b += 1;
            let ep_k = ep_key_name.clone();
            async move {
                if let Some(mut c) = cache_ref.redis_connection() {
                    let _: i64 = redis::cmd("INCR")
                        .arg(&ep_k)
                        .query_async(&mut c)
                        .await
                        .expect("incr on every attempt");
                }
            }
        })
        .await;
    assert!(
        !exhaust_res,
        "invalidate must fail closed (false) after 3 consecutive -1 mismatches"
    );
    assert_eq!(hook_attempts_b, 3);
    let kept_raw: Option<String> = redis::cmd("GET")
        .arg(&exhaust_ver.rkey)
        .query_async(&mut raw_conn)
        .await
        .expect("raw get after 3 mismatches");
    assert_eq!(
        kept_raw.as_deref(),
        Some("\"keep-on-exhaust\""),
        "every aborted -1 attempt must preserve the live Redis key as pure JSON"
    );

    // 7. Live Redis open-breaker (!has_redis() on usable connection) fails open to L1 and flushes pending offline prefix bump on recovery.
    let live_breaker = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:livebrk:{}:", uuid::Uuid::new_v4().simple()),
        circuit_failure_threshold: 2,
        circuit_cooldowns_ms: vec![120],
        ..GatewayCacheConfig::default()
    })
    .await;
    assert!(live_breaker.is_redis_configured());
    assert!(live_breaker.has_redis());
    assert!(live_breaker.redis_connection().is_some());

    live_breaker
        .set(
            "dash:rust_off_r14",
            &"old-dash-r14".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    live_breaker.delete_l1("dash:rust_off_r14");
    assert_eq!(
        live_breaker
            .get::<String>("dash:rust_off_r14", &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("old-dash-r14")
    );
    live_breaker.delete_l1("dash:rust_off_r14");

    // Trip breaker from usable Redis connection -> suppresses has_redis() and redis_connection().
    live_breaker.record_l2_error();
    live_breaker.record_l2_error();
    assert!(live_breaker.is_redis_circuit_open());
    assert!(!live_breaker.has_redis());
    assert!(live_breaker.redis_connection().is_none());

    let brk_ep = live_breaker.invalidate_epoch();
    let brk_ok = live_breaker
        .set_checked_if_epoch_and_gen(
            "apikey:auth:brk_ok",
            &"l1-fail-open".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            brk_ep,
            None,
        )
        .await;
    assert_eq!(brk_ok, CheckedSetOutcome::RedisUnavailable);
    assert_eq!(
        live_breaker
            .get_l1::<String>("apikey:auth:brk_ok")
            .as_deref(),
        Some("l1-fail-open")
    );
    let brk_stale = live_breaker
        .set_checked_if_epoch_and_gen(
            "apikey:auth:brk_stale",
            &"l1-stale".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["apikey:", "apikey:auth:"],
            brk_ep.saturating_add(1),
            None,
        )
        .await;
    assert_eq!(brk_stale, CheckedSetOutcome::StaleGeneration);
    assert!(
        live_breaker
            .get_l1::<String>("apikey:auth:brk_stale")
            .is_none()
    );

    // Offline prefix invalidation records pending_redis_bump = true without bumping confirmed_epoch.
    let (_rm_off, l2_off_ok) = live_breaker
        .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("off_mut_r14"))
        .await;
    assert!(!l2_off_ok);
    assert_eq!(
        live_breaker.epochs.get("dash:").map(|e| (
            e.confirmed_epoch,
            e.speculative_epoch,
            e.pending_redis_bump
        )),
        Some((0, Some(1), true))
    );

    // Once breaker cooldown elapses, post-recovery lookup flushes INCR to Redis and does NOT revive old L2 entry.
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(live_breaker.redis_connection().is_some());
    assert!(
        live_breaker
            .get::<String>("dash:rust_off_r14", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "post-recovery lookup must flush pending prefix bump and miss old dashboard L2 entry"
    );
    assert_eq!(
        live_breaker.epochs.get("dash:").map(|e| (
            e.confirmed_epoch,
            e.speculative_epoch,
            e.pending_redis_bump
        )),
        Some((1, None, false))
    );

    // 7b. Isolated exact-only bypass_l2_keys (no prefix bump) AND peer non-apikey prefix remote bypass_all_l2.
    let peer_cfg = GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: live_breaker.key_prefix.clone(),
        ..GatewayCacheConfig::default()
    };
    let peer_cache = GatewayCache::connect(peer_cfg).await;
    peer_cache
        .set(
            "dash:exact_only_r16",
            &"stale-exact-only".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    peer_cache.delete_l1("dash:exact_only_r16");
    assert_eq!(
        peer_cache
            .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("stale-exact-only"),
        "exact_only_r16 must hit L2 before exact-only remote bypass_l2_keys invalidation"
    );
    peer_cache.delete_l1("dash:exact_only_r16");
    let exact_only_payload = RemoteInvalidationPayload {
        origin: Some("origin-down".to_string()),
        keys: vec!["dash:exact_only_r16".to_string()],
        prefixes: Vec::new(),
        epochs: BTreeMap::new(),
        bypass_l2_keys: vec!["dash:exact_only_r16".to_string()],
        bypass_all_l2: false,
        committed_billing_ops: Vec::new(),
    };
    peer_cache.apply_remote_invalidation(&serde_json::to_string(&exact_only_payload).unwrap());
    assert!(
        peer_cache
            .epochs
            .get("dash:")
            .is_none_or(|e| !e.pending_redis_bump),
        "exact-only bypass must not mark dash: prefix bump pending"
    );
    assert!(
        peer_cache
            .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "exact bypass_l2_keys without prefix bump must suppress stale L2 lookup even with Redis connected"
    );
    peer_cache.set_l1(
        "dash:exact_only_r16",
        &"repopulated-l1".to_string(),
        Duration::from_secs(30),
    );
    assert!(peer_cache.get_l1_raw("dash:exact_only_r16").is_none());
    assert!(peer_cache.get_l1::<String>("dash:exact_only_r16").is_none());
    assert!(
        peer_cache
            .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "repopulated L1 must stay suppressed while exact-key skip is active"
    );
    peer_cache.set_l1(
        "dash:rwlock_hook_check",
        &"hook-ok".to_string(),
        Duration::from_secs(30),
    );
    assert!(
        peer_cache
            .get_l1_raw_with_hook("dash:rwlock_hook_check", || {
                assert!(
                    peer_cache.l1_invalidation_gate.try_write().is_none(),
                    "get_l1_raw must hold l1_invalidation_gate read guard across skip check and L1 lookup"
                );
            })
            .is_some()
    );
    let exact_ver = peer_cache
        .read_key_version("dash:exact_only_r16", &["dash:"])
        .await
        .expect("exact_ver");
    assert_eq!(
        peer_cache
            .set_checked_if_epoch_and_gen(
                "dash:exact_only_r16",
                &"fresh-exact-only".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                peer_cache.invalidate_epoch(),
                Some(&exact_ver),
            )
            .await,
        CheckedSetOutcome::Written
    );
    assert_eq!(
        peer_cache
            .get::<String>("dash:exact_only_r16", &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("fresh-exact-only")
    );

    peer_cache
        .set(
            "dash:peer_r15",
            &"stale-peer-dash".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    let peer_payload = RemoteInvalidationPayload {
        origin: Some("origin-down".to_string()),
        keys: Vec::new(),
        prefixes: vec!["dash:".to_string()],
        epochs: BTreeMap::new(),
        bypass_l2_keys: Vec::new(),
        bypass_all_l2: true,
        committed_billing_ops: Vec::new(),
    };
    peer_cache.apply_remote_invalidation(&serde_json::to_string(&peer_payload).unwrap());
    assert!(peer_cache.get_l1::<String>("dash:peer_r15").is_none());
    assert!(
        peer_cache
            .epochs
            .get("dash:")
            .is_some_and(|e| e.pending_redis_bump)
    );
    assert!(
        peer_cache
            .get::<String>("dash:peer_r15", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "peer bypass_all_l2 on dash: must flush INCR before L2 read"
    );
    assert!(
        peer_cache
            .epochs
            .get("dash:")
            .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 2)
    );

    // 7c. Concurrent second offline invalidation during flush INCR #1 preserves pending_redis_bump and flushes INCR #2.
    live_breaker.record_l2_error();
    live_breaker.record_l2_error();
    assert!(!live_breaker.has_redis());
    let (_rm_r15, ok_r15_off) = live_breaker
        .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("off_1"))
        .await;
    assert!(!ok_r15_off);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(live_breaker.has_redis());

    let breaker_for_hook = &live_breaker;
    let (flushed, _) = live_breaker
        .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
            breaker_for_hook.record_l2_error();
            breaker_for_hook.record_l2_error();
            let _ = breaker_for_hook
                .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("off_2"))
                .await;
        })
        .await;
    assert!(
        !flushed,
        "concurrent second invalidation must keep pending_redis_bump = true"
    );
    let ep_after_hook = live_breaker.epochs.get("dash:").map(|e| {
        (
            e.confirmed_epoch,
            e.speculative_epoch,
            e.pending_redis_bump,
            e.pending_bump_seq,
        )
    });
    assert!(ep_after_hook.is_some_and(|(conf, spec, pend, _seq)| pend
        && conf >= 3
        && spec.is_some_and(|s| s >= conf.saturating_add(1))));
    tokio::time::sleep(Duration::from_millis(160)).await;
    let ep_conf = ep_after_hook.unwrap().0;
    let seed_cache = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: live_breaker.key_prefix.clone(),
        ..GatewayCacheConfig::default()
    })
    .await;
    seed_cache
        .set(
            "dash:race_r15",
            &"stale-at-conf".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    assert!(
        live_breaker
            .get::<String>("dash:race_r15", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "post-recovery get must flush INCR #2 past intermediate confirmed epoch"
    );
    assert!(
        live_breaker
            .epochs
            .get("dash:")
            .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch > ep_conf)
    );

    // 7d. Exact-only bypass_l2_keys arriving between flush_pending_prefix_bumps and L2 read must miss and not backfill L1.
    peer_cache
        .set(
            "dash:inflight_skip_r16",
            &"stale-inflight-r16".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    peer_cache.delete_l1("dash:inflight_skip_r16");
    assert_eq!(
        peer_cache
            .get::<String>(
                "dash:inflight_skip_r16",
                &["dash:"],
                Duration::from_secs(30)
            )
            .await
            .as_deref(),
        Some("stale-inflight-r16")
    );
    peer_cache.delete_l1("dash:inflight_skip_r16");
    let peer_ref = &peer_cache;
    let inflight_res = peer_cache
        .get_with_after_flush_hook::<String, _, _>(
            "dash:inflight_skip_r16",
            &["dash:"],
            Duration::from_secs(30),
            || async move {
                let p = RemoteInvalidationPayload {
                    origin: Some("origin-inflight".to_string()),
                    keys: vec!["dash:inflight_skip_r16".to_string()],
                    prefixes: Vec::new(),
                    epochs: BTreeMap::new(),
                    bypass_l2_keys: vec!["dash:inflight_skip_r16".to_string()],
                    bypass_all_l2: false,
                    committed_billing_ops: Vec::new(),
                };
                peer_ref.apply_remote_invalidation(&serde_json::to_string(&p).unwrap());
            },
        )
        .await;
    assert!(inflight_res.is_none());
    assert!(
        peer_cache
            .get_l1::<String>("dash:inflight_skip_r16")
            .is_none()
    );

    // 7e. Partial payload.epochs must reset synced_at on listed prefixes omitted from payload.epochs.
    let partial_cfg = GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:partial:{}:", uuid::Uuid::new_v4().simple()),
        ..GatewayCacheConfig::default()
    };
    let partial_peer = GatewayCache::connect(partial_cfg.clone()).await;
    let mut partial_conn = partial_peer.redis_connection().expect("partial conn");
    let _: () = redis::cmd("SET")
        .arg(partial_peer.epoch_redis_key("entity:"))
        .arg("1")
        .query_async(&mut partial_conn)
        .await
        .expect("seed entity epoch 1");
    let _: () = redis::cmd("SET")
        .arg(partial_peer.epoch_redis_key("dash:"))
        .arg("1")
        .query_async(&mut partial_conn)
        .await
        .expect("seed dash epoch 1");
    partial_peer
        .set(
            "dash:partial_r16",
            &"stale-partial-r16".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    partial_peer.delete_l1("dash:partial_r16");
    let partial_now = Instant::now();
    partial_peer.epochs.insert(
        "entity:".to_string(),
        EpochEntry {
            confirmed_epoch: 1,
            speculative_epoch: None,
            pending_redis_bump: false,
            pending_bump_seq: 0,
            flushed_global_bypass_seq: 0,
            synced_at: Some(partial_now),
        },
    );
    partial_peer.epochs.insert(
        "dash:".to_string(),
        EpochEntry {
            confirmed_epoch: 1,
            speculative_epoch: None,
            pending_redis_bump: false,
            pending_bump_seq: 0,
            flushed_global_bypass_seq: 0,
            synced_at: Some(partial_now),
        },
    );
    assert_eq!(
        partial_peer
            .get::<String>("dash:partial_r16", &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("stale-partial-r16")
    );
    partial_peer.delete_l1("dash:partial_r16");
    let _: () = redis::cmd("SET")
        .arg(partial_peer.epoch_redis_key("dash:"))
        .arg("2")
        .query_async(&mut partial_conn)
        .await
        .expect("bump dash epoch to 2");
    let partial_payload = RemoteInvalidationPayload {
        origin: Some("origin-partial".to_string()),
        keys: Vec::new(),
        prefixes: vec!["entity:".to_string(), "dash:".to_string()],
        epochs: BTreeMap::from([("entity:".to_string(), 2)]),
        bypass_l2_keys: Vec::new(),
        bypass_all_l2: false,
        committed_billing_ops: Vec::new(),
    };
    partial_peer.apply_remote_invalidation(&serde_json::to_string(&partial_payload).unwrap());
    assert!(
        partial_peer
            .epochs
            .get("entity:")
            .is_some_and(|e| e.confirmed_epoch == 2 && e.synced_at.is_some())
    );
    assert!(
        partial_peer
            .epochs
            .get("dash:")
            .is_some_and(|e| e.synced_at.is_none()),
        "dash: omitted from partial payload.epochs must reset synced_at to None"
    );
    assert!(
        partial_peer
            .get::<String>("dash:partial_r16", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "partial_peer.get must resync dash: epoch from Redis and miss stale L2"
    );

    // 7f. Late completion of older seq 1 after seq 2 already completed must not re-arm pending_redis_bump or evict L1.
    live_breaker.record_l2_error();
    live_breaker.record_l2_error();
    let (_, ok_rev_off) = live_breaker
        .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("rev_off_1"))
        .await;
    assert!(!ok_rev_off);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(live_breaker.has_redis());
    let breaker_for_rev = &live_breaker;
    let (flushed_rev, _) = live_breaker
        .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
            let (_rm2, ok2) = breaker_for_rev
                .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("rev_on_2"))
                .await;
            assert!(ok2);
            breaker_for_rev.set_l1(
                "dash:rev_r16",
                &"fresh-rev-r16".to_string(),
                Duration::from_secs(30),
            );
        })
        .await;
    assert!(
        flushed_rev,
        "late seq 1 completion after completed seq 2 must report cleared = true"
    );
    assert!(
        live_breaker
            .epochs
            .get("dash:")
            .is_some_and(|e| !e.pending_redis_bump
                && e.speculative_epoch.is_none()
                && e.confirmed_epoch >= 6),
        "late seq 1 must preserve seq 2 confirmed epoch and not re-arm pending_redis_bump"
    );
    assert_eq!(
        live_breaker.get_l1::<String>("dash:rev_r16").as_deref(),
        Some("fresh-rev-r16"),
        "late seq 1 must not evict fresh L1 written after seq 2 completed"
    );

    // 7f-b. Combined: late non-advancing seq 1 completion after partial-epoch synced_at = None must preserve None.
    let combo_cfg = GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:combo:{}:", uuid::Uuid::new_v4().simple()),
        circuit_failure_threshold: 2,
        circuit_cooldowns_ms: vec![120],
        ..GatewayCacheConfig::default()
    };
    let combo_peer = GatewayCache::connect(combo_cfg).await;
    let mut combo_conn = combo_peer.redis_connection().expect("combo conn");
    let _: () = redis::cmd("SET")
        .arg(combo_peer.epoch_redis_key("entity:"))
        .arg("1")
        .query_async(&mut combo_conn)
        .await
        .expect("combo entity 1");
    let _: () = redis::cmd("SET")
        .arg(combo_peer.epoch_redis_key("dash:"))
        .arg("1")
        .query_async(&mut combo_conn)
        .await
        .expect("combo dash 1");
    combo_peer.record_l2_error();
    combo_peer.record_l2_error();
    let (_, combo_off_ok) = combo_peer
        .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("combo_off_1"))
        .await;
    assert!(!combo_off_ok);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(combo_peer.has_redis());

    let combo_ref = &combo_peer;
    let combo_key = "dash:combo_at_ep3";
    let mut combo_conn_hook = combo_peer.redis_connection().expect("combo hook conn");
    let (flushed_combo, _) = combo_peer
        .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
            let (_rm, ok2) = combo_ref
                .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("combo_on_2"))
                .await;
            assert!(ok2);
            combo_ref
                .set(
                    combo_key,
                    &"stale-at-ep3".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await;
            combo_ref.delete_l1(combo_key);
            let _: i64 = redis::cmd("INCR")
                .arg(combo_ref.epoch_redis_key("dash:"))
                .query_async(&mut combo_conn_hook)
                .await
                .expect("advance dash epoch to 4");
            let partial_payload = RemoteInvalidationPayload {
                origin: Some("origin-combo".to_string()),
                keys: Vec::new(),
                prefixes: vec!["entity:".to_string(), "dash:".to_string()],
                epochs: BTreeMap::from([("entity:".to_string(), 9)]),
                bypass_l2_keys: Vec::new(),
                bypass_all_l2: false,
                committed_billing_ops: Vec::new(),
            };
            combo_ref.apply_remote_invalidation(&serde_json::to_string(&partial_payload).unwrap());
        })
        .await;
    assert!(flushed_combo);
    assert!(
        combo_peer
            .epochs
            .get("dash:")
            .is_some_and(|e| !e.pending_redis_bump
                && e.confirmed_epoch == 3
                && e.synced_at.is_none()),
        "late non-advancing seq 1 must preserve synced_at = None cleared by partial-epoch payload"
    );
    assert!(
        combo_peer
            .get::<String>(combo_key, &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "combo get must run MGET (to epoch 4) and miss stale epoch-3 entry"
    );

    // 7g. Atomic conditional expiry cleanup in is_key_l2_skipped AND failed epoch MGET fails closed to L2 miss.
    combo_peer
        .set(
            "dash:renew_skip_r17",
            &"stale-renew-r17".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    combo_peer.delete_l1("dash:renew_skip_r17");
    combo_peer.l2_skip_keys_until.insert(
        "dash:renew_skip_r17".to_string(),
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now),
    );
    let skip_after_concurrent_renew =
        combo_peer.is_key_l2_skipped_with_before_cleanup_hook("dash:renew_skip_r17", || {
            combo_peer.mark_key_l2_skipped("dash:renew_skip_r17", Duration::from_secs(30));
        });
    assert!(
        skip_after_concurrent_renew,
        "renewed skip marker must survive expired-entry cleanup"
    );
    assert!(
        combo_peer
            .l2_skip_keys_until
            .contains_key("dash:renew_skip_r17")
    );
    assert!(
        combo_peer
            .get::<String>("dash:renew_skip_r17", &["dash:"], Duration::from_secs(30))
            .await
            .is_none()
    );

    partial_peer
        .set(
            "dash:mget_fail_r17",
            &"stale-mget-fail".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
        )
        .await;
    partial_peer.delete_l1("dash:mget_fail_r17");
    assert_eq!(
        partial_peer
            .get::<String>("dash:mget_fail_r17", &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("stale-mget-fail")
    );
    partial_peer.delete_l1("dash:mget_fail_r17");
    if let Some(mut e) = partial_peer.epochs.get_mut("dash:") {
        e.synced_at = None;
    }
    partial_peer
        .fail_next_epoch_mget
        .store(true, Ordering::Release);
    assert!(
        partial_peer
            .get::<String>("dash:mget_fail_r17", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "failed epoch refresh MGET must fail closed to L2 miss"
    );
    assert!(
        partial_peer
            .get_l1::<String>("dash:mget_fail_r17")
            .is_none()
    );
    if let Some(mut e) = partial_peer.epochs.get_mut("dash:") {
        e.synced_at = None;
    }
    partial_peer
        .fail_next_epoch_mget
        .store(true, Ordering::Release);
    assert!(
        !partial_peer
            .set_checked(
                "dash:mget_fail_set_r18",
                &"v".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await,
        "failed epoch refresh MGET must fail set_checked L2 write cleanly"
    );

    // 7f-c. Concurrent flushes sharing the same pending_bump_seq: late Flush B after Flush A + partial invalidation must preserve synced_at = None.
    let same_seq_cfg = GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:sameseq:{}:", uuid::Uuid::new_v4().simple()),
        circuit_failure_threshold: 2,
        circuit_cooldowns_ms: vec![120],
        ..GatewayCacheConfig::default()
    };
    let same_seq_peer = GatewayCache::connect(same_seq_cfg).await;
    let mut same_seq_conn = same_seq_peer.redis_connection().expect("same_seq conn");
    let _: () = redis::cmd("SET")
        .arg(same_seq_peer.epoch_redis_key("entity:"))
        .arg("1")
        .query_async(&mut same_seq_conn)
        .await
        .expect("same_seq entity 1");
    let _: () = redis::cmd("SET")
        .arg(same_seq_peer.epoch_redis_key("dash:"))
        .arg("24")
        .query_async(&mut same_seq_conn)
        .await
        .expect("same_seq dash 24");
    same_seq_peer.record_l2_error();
    same_seq_peer.record_l2_error();
    let (_, same_off_ok) = same_seq_peer
        .invalidate_prefixes_async_checked(&["dash:".to_string()], Some("same_seq_off"))
        .await;
    assert!(!same_off_ok);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(same_seq_peer.has_redis());

    let ss_ref = &same_seq_peer;
    let ss_key = "dash:same_seq_r18";
    let mut ss_conn_hook = same_seq_peer.redis_connection().expect("ss hook conn");
    let (flushed_same_seq, _) = same_seq_peer
        .flush_pending_prefix_bumps_with_hook(&["dash:".to_string()], || async move {
            assert!(
                ss_ref
                    .flush_pending_prefix_bumps(&["dash:".to_string()])
                    .await,
                "Flush A capturing same pending_bump_seq must succeed"
            );
            ss_ref
                .set(
                    ss_key,
                    &"stale-same-seq-26".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await;
            ss_ref.delete_l1(ss_key);
            let _: i64 = redis::cmd("INCR")
                .arg(ss_ref.epoch_redis_key("dash:"))
                .query_async(&mut ss_conn_hook)
                .await
                .expect("advance dash epoch to 27");
            let partial_payload = RemoteInvalidationPayload {
                origin: Some("origin-sameseq".to_string()),
                keys: Vec::new(),
                prefixes: vec!["entity:".to_string(), "dash:".to_string()],
                epochs: BTreeMap::from([("entity:".to_string(), 9)]),
                bypass_l2_keys: Vec::new(),
                bypass_all_l2: false,
                committed_billing_ops: Vec::new(),
            };
            ss_ref.apply_remote_invalidation(&serde_json::to_string(&partial_payload).unwrap());
        })
        .await;
    assert!(flushed_same_seq);
    assert!(
        same_seq_peer
            .epochs
            .get("dash:")
            .is_some_and(|e| !e.pending_redis_bump
                && e.confirmed_epoch == 26
                && e.synced_at.is_none()),
        "late same-seq Flush B after Flush A + partial invalidation must preserve synced_at = None"
    );
    assert!(
        same_seq_peer
            .get::<String>(ss_key, &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "same_seq_peer get must refresh epoch 27 via MGET and miss epoch-26 entry"
    );

    // 7h. set_checked rejects concurrent prefix invalidation during flush await and rejects exact-skipped keys.
    let mut hook_set_conn = same_seq_peer.redis_connection().expect("hook set conn");
    let hook_set_ref = &same_seq_peer;
    let set_aborted = same_seq_peer
        .set_checked_with_after_flush_hook(
            "dash:stale_set_r19",
            &"stale-val-r19".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async move {
                let _: () = redis::cmd("SET")
                    .arg(hook_set_ref.epoch_redis_key("dash:"))
                    .arg("28")
                    .query_async(&mut hook_set_conn)
                    .await
                    .expect("advance dash epoch to 28");
                let remote = RemoteInvalidationPayload {
                    origin: Some("origin-r19".to_string()),
                    keys: Vec::new(),
                    prefixes: vec!["dash:".to_string()],
                    epochs: BTreeMap::from([("dash:".to_string(), 28)]),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: false,
                    committed_billing_ops: Vec::new(),
                };
                hook_set_ref.apply_remote_invalidation(&serde_json::to_string(&remote).unwrap());
            },
        )
        .await;
    assert!(
        !set_aborted,
        "set_checked must fail closed when peer invalidation arrives during flush await"
    );
    assert!(
        same_seq_peer
            .get::<String>("dash:stale_set_r19", &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "stale set_checked must never land in the new epoch-28 Redis namespace"
    );

    let skip_set_payload = RemoteInvalidationPayload {
        origin: Some("origin-skip-r19".to_string()),
        keys: vec!["dash:skip_set_r19".to_string()],
        prefixes: Vec::new(),
        epochs: BTreeMap::new(),
        bypass_l2_keys: vec!["dash:skip_set_r19".to_string()],
        bypass_all_l2: false,
        committed_billing_ops: Vec::new(),
    };
    same_seq_peer.apply_remote_invalidation(&serde_json::to_string(&skip_set_payload).unwrap());
    assert!(
        !same_seq_peer
            .set_checked(
                "dash:skip_set_r19",
                &"should-not-write".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await,
        "set_checked must fail on exact-skipped key"
    );
    assert!(
        same_seq_peer
            .get::<String>("dash:skip_set_r19", &["dash:"], Duration::from_secs(30))
            .await
            .is_none()
    );

    // 7i. Round-20: per-key L1 write ownership across self-bump flush and failed flush cleanup.
    // Case 1: Concurrent newer set B completes while set A pauses after Redis SET following a self-bump flush;
    // set A must NOT overwrite B's newer L1 value when A restores L1.
    same_seq_peer.invalidate_prefix_local("dash:", true);
    let race_key = "dash:r20_owner_race";
    let peer_ref_r20 = &same_seq_peer;
    let set_a_ok = same_seq_peer
        .set_checked_with_hooks(
            race_key,
            &"older-A".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async {},
            || async move {
                let set_b_ok = peer_ref_r20
                    .set_checked(
                        race_key,
                        &"newer-B".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await;
                assert!(set_b_ok, "concurrent set B must succeed");
            },
        )
        .await;
    assert!(set_a_ok, "set A must report success after its Redis SET");
    assert_eq!(
        same_seq_peer.get_l1::<String>(race_key),
        Some("newer-B".to_string()),
        "set A self-bump L1 restore must not overwrite newer write B"
    );
    assert!(
        same_seq_peer.active_set_owners.is_empty(),
        "active_set_owners must return to empty after concurrent sets finish"
    );

    // Case 2: Solo self-bump flush restore still repopulates L1 when uncontested.
    same_seq_peer.invalidate_prefix_local("dash:", true);
    assert!(
        same_seq_peer
            .set_checked(
                "dash:r20_solo_restore",
                &"solo-val".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    assert_eq!(
        same_seq_peer.get_l1::<String>("dash:r20_solo_restore"),
        Some("solo-val".to_string()),
        "solo self-bump set_checked must still restore L1"
    );
    assert!(same_seq_peer.active_set_owners.is_empty());

    // Case 3: Failed flush when a global bypass arrives during flush await must evict the rejected entry.
    same_seq_peer.invalidate_prefix_local("dash:", true);
    same_seq_peer
        .fail_next_prefix_flush
        .store(true, Ordering::Release);
    let failed_flush_key = "dash:r20_failed_flush";
    let ff_ref = &same_seq_peer;
    let failed_flush_ok = same_seq_peer
        .set_checked_with_after_flush_hook(
            failed_flush_key,
            &"rejected-val".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async move {
                let bypass_payload = RemoteInvalidationPayload {
                    origin: Some("origin-r20-ff".to_string()),
                    keys: Vec::new(),
                    prefixes: Vec::new(),
                    epochs: BTreeMap::new(),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: true,
                    committed_billing_ops: Vec::new(),
                };
                ff_ref.apply_remote_invalidation(&serde_json::to_string(&bypass_payload).unwrap());
            },
        )
        .await;
    assert!(!failed_flush_ok, "failed flush must return false");
    *same_seq_peer.l2_skip_all_until.lock() = None;
    assert!(
        same_seq_peer.get_l1::<String>(failed_flush_key).is_none(),
        "rejected speculative L1 entry must be evicted when global bypass arrives during failed flush"
    );

    // Case 4: Failed flush cleanup must NOT evict a newer owner's L1 entry.
    same_seq_peer.invalidate_prefix_local("dash:", true);
    same_seq_peer
        .fail_next_prefix_flush
        .store(true, Ordering::Release);
    let failed_owned_key = "dash:r20_failed_flush_owned";
    let ff_owned_ref = &same_seq_peer;
    let failed_owned_ok = same_seq_peer
        .set_checked_with_after_flush_hook(
            failed_owned_key,
            &"stale-A".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async move {
                let bypass_payload = RemoteInvalidationPayload {
                    origin: Some("origin-r20-ff2".to_string()),
                    keys: Vec::new(),
                    prefixes: Vec::new(),
                    epochs: BTreeMap::new(),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: true,
                    committed_billing_ops: Vec::new(),
                };
                ff_owned_ref
                    .apply_remote_invalidation(&serde_json::to_string(&bypass_payload).unwrap());
                *ff_owned_ref.l2_skip_all_until.lock() = None;
                ff_owned_ref.set_l1(
                    failed_owned_key,
                    &"newer-after-bypass".to_string(),
                    Duration::from_secs(30),
                );
            },
        )
        .await;
    assert!(!failed_owned_ok);
    assert_eq!(
        same_seq_peer.get_l1::<String>(failed_owned_key),
        Some("newer-after-bypass".to_string()),
        "failed flush cleanup must not delete newer writer's L1 entry"
    );
    assert!(same_seq_peer.active_set_owners.is_empty());

    // Case 5 (Round-21): Post-SET unrelated invalidation + concurrent newer write B ("newer-B" != "older-A")
    // must keep B in both L1 and Redis.
    let post_race_key = "dash:r21_post_set_race";
    let peer_r21_a = &same_seq_peer;
    let post_race_ok = same_seq_peer
        .set_checked_with_hooks(
            post_race_key,
            &"older-A".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async {},
            || async move {
                let entity_inv = RemoteInvalidationPayload {
                    origin: Some("origin-r21-post1".to_string()),
                    keys: Vec::new(),
                    prefixes: vec!["entity:".to_string()],
                    epochs: BTreeMap::new(),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: false,
                    committed_billing_ops: Vec::new(),
                };
                peer_r21_a.apply_remote_invalidation(&serde_json::to_string(&entity_inv).unwrap());
                let ok_b = peer_r21_a
                    .set_checked(
                        post_race_key,
                        &"newer-B".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await;
                assert!(ok_b, "concurrent newer set B must succeed");
            },
        )
        .await;
    assert!(!post_race_ok, "aborted older set A must return false");
    assert_eq!(
        same_seq_peer.get_l1::<String>(post_race_key),
        Some("newer-B".to_string()),
        "aborted older set A post-SET cleanup must preserve newer B in L1"
    );
    let post_race_rkey = same_seq_peer
        .resolve_redis_key_checked(post_race_key, &["dash:"])
        .await
        .expect("resolve post_race_rkey");
    let mut r21_conn = same_seq_peer.redis_connection().expect("r21 conn");
    let post_race_redis: Option<String> = redis::cmd("GET")
        .arg(&post_race_rkey)
        .query_async(&mut r21_conn)
        .await
        .expect("redis get post_race_key");
    assert_eq!(post_race_redis.as_deref(), Some("\"newer-B\""));

    // Case 6 (Round-21): Post-SET unrelated invalidation + concurrent newer write B with identical payload
    // must also keep B in both L1 and Redis.
    let post_same_key = "dash:r21_post_set_same";
    let peer_r21_same = &same_seq_peer;
    let post_same_ok = same_seq_peer
        .set_checked_with_hooks(
            post_same_key,
            &"same-val".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async {},
            || async move {
                let entity_inv = RemoteInvalidationPayload {
                    origin: Some("origin-r21-same".to_string()),
                    keys: Vec::new(),
                    prefixes: vec!["entity:".to_string()],
                    epochs: BTreeMap::new(),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: false,
                    committed_billing_ops: Vec::new(),
                };
                peer_r21_same
                    .apply_remote_invalidation(&serde_json::to_string(&entity_inv).unwrap());
                let ok_b = peer_r21_same
                    .set_checked(
                        post_same_key,
                        &"same-val".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await;
                assert!(ok_b, "identical-payload set B must succeed");
            },
        )
        .await;
    assert!(!post_same_ok);
    assert_eq!(
        same_seq_peer.get_l1::<String>(post_same_key),
        Some("same-val".to_string()),
        "identical-payload newer B must remain in L1"
    );
    let post_same_rkey = same_seq_peer
        .resolve_redis_key_checked(post_same_key, &["dash:"])
        .await
        .expect("resolve post_same_rkey");
    let post_same_redis: Option<String> = redis::cmd("GET")
        .arg(&post_same_rkey)
        .query_async(&mut r21_conn)
        .await
        .expect("redis get post_same_key");
    assert_eq!(post_same_redis.as_deref(), Some("\"same-val\""));

    // Case 7 (Round-21/24): Post-SET solo bypass_all_l2 invalidation clears own L1, bumps global_bypass_seq,
    // and causes subsequent read (even after l2_skip_all_until expires) to flush epoch INCR and miss.
    let post_solo_key = "dash:r21_post_set_solo";
    let peer_r21_solo = &same_seq_peer;
    let post_solo_ok = same_seq_peer
        .set_checked_with_hooks(
            post_solo_key,
            &"stale-solo".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async {},
            || async move {
                let bypass_payload = RemoteInvalidationPayload {
                    origin: Some("origin-r21-solo".to_string()),
                    keys: Vec::new(),
                    prefixes: Vec::new(),
                    epochs: BTreeMap::new(),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: true,
                    committed_billing_ops: Vec::new(),
                };
                peer_r21_solo
                    .apply_remote_invalidation(&serde_json::to_string(&bypass_payload).unwrap());
            },
        )
        .await;
    assert!(
        !post_solo_ok,
        "solo post-SET aborted write must return false"
    );
    *same_seq_peer.l2_skip_all_until.lock() = None;
    assert!(
        same_seq_peer.get_l1::<String>(post_solo_key).is_none(),
        "solo aborted write must be removed from L1"
    );
    assert!(
        same_seq_peer
            .get::<String>(post_solo_key, &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "global bypass seq flush must orphan solo aborted Redis entry across epoch bump"
    );
    assert!(same_seq_peer.active_set_owners.is_empty());

    // Case 8 (Round-22/24): Cross-replica identical-bytes write B after A aborts must preserve B in Redis & B's L1 as pure JSON.
    let replica_b = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: same_seq_peer.key_prefix.clone(),
        ..GatewayCacheConfig::default()
    })
    .await;
    let xrep_key = "dash:r22_cross_replica";
    let peer_r22_xrep = &same_seq_peer;
    let rep_b_ref = &replica_b;
    let xrep_a_ok = same_seq_peer
        .set_checked_with_hooks(
            xrep_key,
            &"same-cross-replica".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async {},
            || async move {
                let entity_inv = RemoteInvalidationPayload {
                    origin: Some("origin-r22-xrep".to_string()),
                    keys: Vec::new(),
                    prefixes: vec!["entity:".to_string()],
                    epochs: BTreeMap::new(),
                    bypass_l2_keys: Vec::new(),
                    bypass_all_l2: false,
                    committed_billing_ops: Vec::new(),
                };
                peer_r22_xrep
                    .apply_remote_invalidation(&serde_json::to_string(&entity_inv).unwrap());
                let b_ok = rep_b_ref
                    .set_checked(
                        xrep_key,
                        &"same-cross-replica".to_string(),
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                        &["dash:"],
                    )
                    .await;
                assert!(b_ok, "replica B identical-bytes write must succeed");
            },
        )
        .await;
    assert!(!xrep_a_ok, "aborted replica A write must return false");
    assert_eq!(
        replica_b.get_l1::<String>(xrep_key),
        Some("same-cross-replica".to_string()),
        "replica B L1 entry must remain intact"
    );
    let xrep_rkey = replica_b
        .resolve_redis_key_checked(xrep_key, &["dash:"])
        .await
        .expect("resolve xrep_rkey");
    let xrep_redis: Option<String> = redis::cmd("GET")
        .arg(&xrep_rkey)
        .query_async(&mut r21_conn)
        .await
        .expect("redis get xrep_key");
    assert_eq!(xrep_redis.as_deref(), Some("\"same-cross-replica\""));

    // Case 9 (Round-24): Unguarded set_checked uses SET_IF_GEN_LUA; concurrent exact-key invalidate
    // before EVAL returns StaleGeneration (0) so zero stale bytes ever land in Redis or L1.
    let r24_pre_key = "dash:r24_pre_eval_inv";
    let rep_b_c9 = &replica_b;
    let pre_eval_ok = same_seq_peer
        .set_checked_with_all_hooks(
            r24_pre_key,
            &"stale-pre-eval".to_string(),
            Duration::from_secs(30),
            Duration::from_secs(30),
            &["dash:"],
            || async {},
            || async move {
                assert!(
                    rep_b_c9
                        .invalidate_key_checked(r24_pre_key, &["dash:"])
                        .await
                );
            },
            || async {},
        )
        .await;
    assert!(
        !pre_eval_ok,
        "unguarded set_checked beaten by key invalidation before EVAL must abort"
    );
    assert!(same_seq_peer.get_l1::<String>(r24_pre_key).is_none());
    let r24_pre_rkey = replica_b
        .resolve_redis_key_checked(r24_pre_key, &["dash:"])
        .await
        .expect("resolve r24_pre_rkey");
    let r24_pre_redis: Option<String> = redis::cmd("GET")
        .arg(&r24_pre_rkey)
        .query_async(&mut r21_conn)
        .await
        .expect("get r24_pre_rkey");
    assert!(r24_pre_redis.is_none());
    assert!(same_seq_peer.active_set_owners.is_empty());

    // Case 10 (Round-24): Persistent pending_key_invalidations survives l2_skip_keys_until expiry and reconnect;
    // once Redis recovers, first get() flushes INVALIDATE_KEY_WITH_GEN_LUA, deletes stale L2, bumps gen:key,
    // and blocks delayed stale SET_IF_GEN_LUA.
    let persist_cache = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:r24pend:{}:", uuid::Uuid::new_v4().simple()),
        ..GatewayCacheConfig::default()
    })
    .await;
    let r24_pend_key = "dash:r24_persist_pend";
    assert!(
        persist_cache
            .set_checked(
                r24_pend_key,
                &"stale-persist".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    let stale_ver_c10 = persist_cache
        .read_key_version(r24_pend_key, &["dash:"])
        .await
        .expect("stale_ver_c10");
    let stale_ep_c10 = persist_cache.invalidate_epoch();
    persist_cache.delete_l1(r24_pend_key);
    let byp_msg_c10 = serde_json::json!({
        "origin": "peer-r24-pend",
        "keys": [r24_pend_key],
        "prefixes": [],
        "bypass_l2_keys": [r24_pend_key],
    })
    .to_string();
    persist_cache.apply_remote_invalidation(&byp_msg_c10);
    // Simulate skip TTL expiry AND reconnect L1 wipe while pending_key_invalidations must remain intact.
    persist_cache.l2_skip_keys_until.clear();
    persist_cache.invalidate_all_after_reconnect("test_reconnect_keeps_pending_key");
    persist_cache.set_l1(
        r24_pend_key,
        &"poison-l1".to_string(),
        Duration::from_secs(30),
    );
    assert!(
        persist_cache.get_l1::<String>(r24_pend_key).is_none(),
        "get_l1 must stay suppressed after reconnect/TTL expiry while pending_key_invalidations holds key"
    );
    // Simulate Redis circuit open: get() must still fail closed.
    for _ in 0..DEFAULT_CIRCUIT_FAILURE_THRESHOLD {
        persist_cache.record_l2_error();
    }
    assert!(persist_cache.is_redis_circuit_open());
    assert!(
        persist_cache
            .get::<String>(r24_pend_key, &["dash:"], Duration::from_secs(30))
            .await
            .is_none()
    );
    // Circuit recovers -> next get() flushes INVALIDATE_KEY_WITH_GEN_LUA, deletes L2, bumps gen:key.
    persist_cache.record_l2_success();
    assert!(!persist_cache.is_redis_circuit_open());
    assert!(
        persist_cache
            .get::<String>(r24_pend_key, &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "recovery get must flush pending_key_invalidations and miss stale Redis value"
    );
    let pend_redis_after: Option<String> = redis::cmd("GET")
        .arg(&stale_ver_c10.rkey)
        .query_async(&mut r21_conn)
        .await
        .expect("get stale_ver_c10");
    assert!(pend_redis_after.is_none());
    assert!(
        persist_cache.read_key_gen(r24_pend_key).await.unwrap_or(0) >= 1,
        "recovery flush must bump gen:key"
    );
    assert_eq!(
        persist_cache
            .set_checked_if_epoch_and_gen(
                r24_pend_key,
                &"delayed-stale-write".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                stale_ep_c10,
                Some(&stale_ver_c10),
            )
            .await,
        CheckedSetOutcome::StaleGeneration,
        "delayed guarded write with pre-flush gen must be rejected"
    );

    // Case 11 (Round-24): 256-entry PendingKeyInvalidationSet FIFO overflow escalates evicted key's
    // prefix to pending_redis_bump = true and survives reconnect/TTL expiry.
    let fifo_cache = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:r24fifo:{}:", uuid::Uuid::new_v4().simple()),
        ..GatewayCacheConfig::default()
    })
    .await;
    let fifo_old_key = "dash:r24_fifo_victim";
    assert!(
        fifo_cache
            .set_checked(
                fifo_old_key,
                &"stale-fifo-victim".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    fifo_cache.delete_l1(fifo_old_key);
    let victim_msg = serde_json::json!({
        "origin": "peer-fifo",
        "keys": [fifo_old_key],
        "prefixes": [],
        "bypass_l2_keys": [fifo_old_key],
    })
    .to_string();
    fifo_cache.apply_remote_invalidation(&victim_msg);
    for idx in 0..MAX_PENDING_KEY_INVALIDATIONS {
        let overflow_k = format!("entity:r24_fill_{idx}");
        let fill_msg = serde_json::json!({
            "origin": "peer-fifo",
            "keys": [overflow_k],
            "prefixes": [],
            "bypass_l2_keys": [overflow_k],
        })
        .to_string();
        fifo_cache.apply_remote_invalidation(&fill_msg);
    }
    assert!(
        fifo_cache
            .epochs
            .get("dash:")
            .is_some_and(|e| e.pending_redis_bump),
        "evicted prefixed key must escalate its dash: prefix to pending_redis_bump"
    );
    fifo_cache.l2_skip_keys_until.clear();
    fifo_cache.invalidate_all_after_reconnect("fifo_reconnect");
    assert!(
        fifo_cache
            .get::<String>(fifo_old_key, &["dash:"], Duration::from_secs(30))
            .await
            .is_none(),
        "escalated dash: prefix bump must orphan stale victim across reconnect"
    );
    assert!(
        fifo_cache
            .epochs
            .get("dash:")
            .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 1)
    );

    // Case 12 (Round-24): Prefixless bypass_all_l2 increments global_bypass_seq for custom prefixes
    // across reconnect & skip expiry, AND atomic MULTI/EXEC GET+PTTL caps L1 TTL.
    let global_cache = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:r24glob:{}:", uuid::Uuid::new_v4().simple()),
        ..GatewayCacheConfig::default()
    })
    .await;
    let custom_key = "customr24:item";
    assert!(
        global_cache
            .set_checked(
                custom_key,
                &"stale-custom".to_string(),
                Duration::from_secs(30),
                Duration::from_millis(1200),
                &["customr24:"],
            )
            .await
    );
    global_cache.delete_l1(custom_key);
    let pttl_hit = global_cache
        .get::<String>(custom_key, &["customr24:"], Duration::from_secs(30))
        .await;
    assert_eq!(pttl_hit.as_deref(), Some("stale-custom"));
    let ttl_entry = global_cache.l1.get(custom_key).expect("backfilled l1");
    let rem_ms = ttl_entry
        .expires_at
        .map(|e| e.saturating_duration_since(Instant::now()).as_millis())
        .unwrap_or(0);
    drop(ttl_entry);
    assert!(
        rem_ms > 0 && rem_ms <= 1250,
        "atomic MULTI/EXEC PTTL must cap L1 TTL"
    );
    global_cache.apply_remote_invalidation(
        r#"{"origin":"peer-global","keys":[],"prefixes":[],"bypass_all_l2":true}"#,
    );
    *global_cache.l2_skip_all_until.lock() = None;
    global_cache.invalidate_all_after_reconnect("global_reconnect");
    assert!(
        global_cache
            .get::<String>(custom_key, &["customr24:"], Duration::from_secs(30))
            .await
            .is_none(),
        "global_bypass_seq must bump customr24: epoch on Redis after reconnect"
    );
    assert!(
        global_cache
            .epochs
            .get("customr24:")
            .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 1)
    );
    assert!(same_seq_peer.active_set_owners.is_empty());

    // Case 13 (Round-25): Prefixless (bare) keys overflowing PendingKeyInvalidationSet escalate
    // BARE_KEY_EPOCH_PREFIX, survive skip TTL expiry + reconnect, and fence stale unversioned Redis entries.
    let bare_fifo_cache = GatewayCache::connect(GatewayCacheConfig {
        redis_url: Some(redis_url.clone()),
        key_prefix: format!("vm2test:r25barefifo:{}:", uuid::Uuid::new_v4().simple()),
        ..GatewayCacheConfig::default()
    })
    .await;
    let bare_victim = "bare_r25_0";
    assert!(
        bare_fifo_cache
            .set_checked(
                bare_victim,
                &"stale-bare-fifo".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &[],
            )
            .await
    );
    bare_fifo_cache.delete_l1(bare_victim);
    for idx in 0..=MAX_PENDING_KEY_INVALIDATIONS {
        let bare_k = format!("bare_r25_{idx}");
        let fill_msg = serde_json::json!({
            "origin": "peer-bare-fifo",
            "keys": [bare_k],
            "prefixes": [],
            "bypass_l2_keys": [bare_k],
        })
        .to_string();
        bare_fifo_cache.apply_remote_invalidation(&fill_msg);
    }
    assert!(
        bare_fifo_cache
            .epochs
            .get(BARE_KEY_EPOCH_PREFIX)
            .is_some_and(|e| e.pending_redis_bump),
        "evicted bare key must escalate BARE_KEY_EPOCH_PREFIX to pending_redis_bump"
    );
    bare_fifo_cache.l2_skip_keys_until.clear();
    bare_fifo_cache.invalidate_all_after_reconnect("bare_fifo_reconnect");
    assert!(
        bare_fifo_cache
            .get::<String>(bare_victim, &[], Duration::from_secs(30))
            .await
            .is_none(),
        "bare key FIFO overflow must bump epoch:__bare__ and miss stale L2 across reconnect"
    );
    assert!(
        bare_fifo_cache
            .epochs
            .get(BARE_KEY_EPOCH_PREFIX)
            .is_some_and(|e| !e.pending_redis_bump && e.confirmed_epoch >= 1)
    );
    assert!(
        bare_fifo_cache
            .set_checked(
                bare_victim,
                &"fresh-bare-after".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &[],
            )
            .await
    );
    assert_eq!(
        bare_fifo_cache
            .get::<String>(bare_victim, &[], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("fresh-bare-after")
    );

    // Case 14 (Round-25): Prefixless bypass_all_l2 also fences bare keys via global_bypass_seq + BARE_KEY_EPOCH_PREFIX,
    // and PTTL == 0 / invalid negative sentinels skip L1 backfill while PTTL == -1 uses max_l1_ttl.
    assert!(
        global_cache
            .set_checked(
                "bare_r25_global",
                &"stale-bare-global".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &[],
            )
            .await
    );
    global_cache.delete_l1("bare_r25_global");
    global_cache.apply_remote_invalidation(
        r#"{"origin":"peer-global-2","keys":[],"prefixes":[],"bypass_all_l2":true}"#,
    );
    *global_cache.l2_skip_all_until.lock() = None;
    global_cache.invalidate_all_after_reconnect("global_bare_reconnect");
    assert!(
        global_cache
            .get::<String>("bare_r25_global", &[], Duration::from_secs(30))
            .await
            .is_none(),
        "global_bypass_seq must bump BARE_KEY_EPOCH_PREFIX and fence bare keys across reconnect"
    );
    let max_cap = Duration::from_secs(30);
    assert_eq!(GatewayCache::resolve_l1_backfill_ttl(0, max_cap), None);
    assert_eq!(GatewayCache::resolve_l1_backfill_ttl(-2, max_cap), None);
    assert_eq!(GatewayCache::resolve_l1_backfill_ttl(-3, max_cap), None);
    assert_eq!(
        GatewayCache::resolve_l1_backfill_ttl(-1, max_cap),
        Some(max_cap)
    );
    assert_eq!(
        GatewayCache::resolve_l1_backfill_ttl(500, max_cap),
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        GatewayCache::resolve_l1_backfill_ttl(999_999, max_cap),
        Some(max_cap)
    );

    // Case 15 (Round-26): Delayed L2 read must never overwrite a newer L1 write (`set_checked`, `set_l1`, or active inflight set).
    let r26_cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: format!("vm2test:r26backfill:{}:", uuid::Uuid::new_v4().simple()),
            ..GatewayCacheConfig::default()
        })
        .await,
    );

    // 15a. Delayed L2 read ("old") completes after concurrent `set_checked("new")`.
    let k_set = "dash:r26_get_vs_set";
    assert!(
        r26_cache
            .set_checked(
                k_set,
                &"old".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    r26_cache.delete_l1(k_set);
    let c_set_ref = Arc::clone(&r26_cache);
    let overlapping = r26_cache
        .get_with_hooks::<String, _, _, _, _>(
            k_set,
            &["dash:"],
            Duration::from_secs(30),
            || async {},
            |_| async move {
                assert!(
                    c_set_ref
                        .set_checked(
                            k_set,
                            &"new".to_string(),
                            Duration::from_secs(30),
                            Duration::from_secs(30),
                            &["dash:"],
                        )
                        .await
                );
            },
        )
        .await;
    assert_eq!(overlapping.as_deref(), Some("old"));
    assert_eq!(
        r26_cache.get_l1::<String>(k_set).as_deref(),
        Some("new"),
        "delayed L2 read must not overwrite newer set_checked L1 value"
    );
    assert_eq!(
        r26_cache
            .get::<String>(k_set, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("new")
    );

    // 15b. Delayed L2 read ("old_l1") completes after concurrent `set_l1("new_l1")`.
    let k_l1 = "dash:r26_get_vs_setl1";
    assert!(
        r26_cache
            .set_checked(
                k_l1,
                &"old_l1".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    r26_cache.delete_l1(k_l1);
    let c_l1_ref = Arc::clone(&r26_cache);
    let overlapping_l1 = r26_cache
        .get_with_hooks::<String, _, _, _, _>(
            k_l1,
            &["dash:"],
            Duration::from_secs(30),
            || async {},
            |_| async move {
                c_l1_ref.set_l1(k_l1, &"new_l1".to_string(), Duration::from_secs(30));
            },
        )
        .await;
    assert_eq!(overlapping_l1.as_deref(), Some("old_l1"));
    assert_eq!(
        r26_cache.get_l1::<String>(k_l1).as_deref(),
        Some("new_l1"),
        "delayed L2 read must not overwrite newer set_l1 value"
    );
    assert_eq!(
        r26_cache
            .get::<String>(k_l1, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("new_l1")
    );

    // 15c-1. Active owner check BEFORE release: reader starts AFTER active_set_owners is installed
    // and L1 is evicted (so `write_seq_snap` matches the writer's initial L1 write and remains
    // `is_unchanged == true`), proving `!active_set_owners.contains_key` alone blocks stale backfill.
    let k_active = "dash:r27_get_while_owner_active";
    assert!(
        r26_cache
            .set_checked(
                k_active,
                &"old_owner_live".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    r26_cache.delete_l1(k_active);
    let owner_installed = Arc::new(tokio::sync::Notify::new());
    let get_finished = Arc::new(tokio::sync::Notify::new());

    let set_active_task = {
        let cache = Arc::clone(&r26_cache);
        let owner_installed = Arc::clone(&owner_installed);
        let get_finished = Arc::clone(&get_finished);
        tokio::spawn(async move {
            let inner_cache = Arc::clone(&cache);
            cache
                .set_checked_with_all_hooks(
                    k_active,
                    &"new_owner_live".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async move {
                        // Evict L1 directly without bumping `l1_key_write_seq` while owner stays live.
                        inner_cache.l1.remove(k_active);
                        owner_installed.notify_one();
                        get_finished.notified().await;
                    },
                    || async {},
                )
                .await
        })
    };
    owner_installed.notified().await;
    assert!(r26_cache.active_set_owners.contains_key(k_active));
    let active_get_res = r26_cache
        .get::<String>(k_active, &["dash:"], Duration::from_secs(30))
        .await;
    assert_eq!(active_get_res.as_deref(), Some("old_owner_live"));
    assert!(
        r26_cache.l1.get(k_active).is_none(),
        "active_set_owners check alone must prevent stale L2 backfill while write is in flight"
    );
    get_finished.notify_one();
    assert!(set_active_task.await.unwrap());
    assert_eq!(
        r26_cache
            .get::<String>(k_active, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("new_owner_live")
    );

    // 15c-2. Release fence AFTER owner release: reader starts AFTER owner is installed and L1 evicted
    // (same initial write seq), pauses at backfill while writer commits Redis (total_bumps == 0,
    // L1 still empty) and releases `active_set_owners`; backfill resumes with `!active_set_owners`
    // and only the release write-seq bump blocks stale L1 backfill.
    let k_released = "dash:r27_get_after_owner_release";
    assert!(
        r26_cache
            .set_checked(
                k_released,
                &"old_owner_released".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    r26_cache.delete_l1(k_released);
    let owner_installed_rel = Arc::new(tokio::sync::Notify::new());
    let l2_read_captured = Arc::new(tokio::sync::Notify::new());
    let set_completed = Arc::new(tokio::sync::Notify::new());

    let set_release_task = {
        let cache = Arc::clone(&r26_cache);
        let owner_installed_rel = Arc::clone(&owner_installed_rel);
        let l2_read_captured = Arc::clone(&l2_read_captured);
        tokio::spawn(async move {
            let inner_cache = Arc::clone(&cache);
            cache
                .set_checked_with_all_hooks(
                    k_released,
                    &"new_owner_released".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                    || async {},
                    || async move {
                        inner_cache.l1.remove(k_released);
                        owner_installed_rel.notify_one();
                        l2_read_captured.notified().await;
                    },
                    || async {},
                )
                .await
        })
    };
    owner_installed_rel.notified().await;
    let get_release_task = {
        let cache = Arc::clone(&r26_cache);
        let l2_read_captured = Arc::clone(&l2_read_captured);
        let set_completed = Arc::clone(&set_completed);
        tokio::spawn(async move {
            cache
                .get_with_hooks::<String, _, _, _, _>(
                    k_released,
                    &["dash:"],
                    Duration::from_secs(30),
                    || async {},
                    |_| async move {
                        l2_read_captured.notify_one();
                        set_completed.notified().await;
                    },
                )
                .await
        })
    };
    let set_release_ok = set_release_task.await.unwrap();
    assert!(set_release_ok);
    assert!(!r26_cache.active_set_owners.contains_key(k_released));
    // Remove newly published L1 without bumping write_seq so `get_release_task` only sees the owner-drop seq fence.
    r26_cache.l1.remove(k_released);
    assert!(r26_cache.l1.get(k_released).is_none());
    set_completed.notify_one();
    let get_release_res = get_release_task.await.unwrap();
    assert_eq!(get_release_res.as_deref(), Some("old_owner_released"));
    assert!(
        r26_cache.l1.get(k_released).is_none(),
        "release write-seq fence must block stale backfill after active_set_owners clears"
    );
    assert_eq!(
        r26_cache
            .get::<String>(k_released, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("new_owner_released")
    );

    // 15e. Corrupted JSON L2 self-heal uses atomic DEL_IF_EQ so newer concurrent Redis values survive.
    let k_corrupt = "dash:r27_corrupt_redis";
    let rkey_corrupt = r26_cache
        .resolve_redis_key_checked(k_corrupt, &["dash:"])
        .await
        .unwrap();
    {
        let mut conn = r26_cache.redis_connection().unwrap();
        let _: () = redis::cmd("SET")
            .arg(&rkey_corrupt)
            .arg("{bad-json")
            .arg("PX")
            .arg(30_000u64)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    let corrupt_race_cache = Arc::clone(&r26_cache);
    let corrupt_res = r26_cache
        .get_with_hooks::<String, _, _, _, _>(
            k_corrupt,
            &["dash:"],
            Duration::from_secs(30),
            || async {},
            |_| async move {
                let mut conn = corrupt_race_cache.redis_connection().unwrap();
                let _: () = redis::cmd("SET")
                    .arg(&rkey_corrupt)
                    .arg("\"fresh-concurrent\"")
                    .arg("PX")
                    .arg(30_000u64)
                    .query_async(&mut conn)
                    .await
                    .unwrap();
            },
        )
        .await;
    assert!(corrupt_res.is_none());
    assert_eq!(
        r26_cache
            .get::<String>(k_corrupt, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("fresh-concurrent")
    );

    // 15d. Uncontested control: normal L2 get still backfills L1 cleanly.
    let k_ctrl = "dash:r26_uncontested";
    assert!(
        r26_cache
            .set_checked(
                k_ctrl,
                &"ctrl".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    r26_cache.delete_l1(k_ctrl);
    assert_eq!(
        r26_cache
            .get::<String>(k_ctrl, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("ctrl")
    );
    assert_eq!(r26_cache.get_l1::<String>(k_ctrl).as_deref(), Some("ctrl"));

    // 15f (Round-30): Concurrent unguarded set_checked writers (same-instance & cross-replica) converge on winner B.
    let k_same_race = "dash:r30_same_instance_set_race";
    let same_race_c = Arc::clone(&r26_cache);
    let paused_a_before_eval = Arc::new(tokio::sync::Notify::new());
    let release_a_before_eval = Arc::new(tokio::sync::Notify::new());
    let paused_a_sig = Arc::clone(&paused_a_before_eval);
    let release_a_sig = Arc::clone(&release_a_before_eval);
    let write_a_task = tokio::spawn(async move {
        same_race_c
            .set_checked_with_all_hooks(
                k_same_race,
                &"old-A".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    paused_a_sig.notify_one();
                    release_a_sig.notified().await;
                },
                || async {},
            )
            .await
    });
    paused_a_before_eval.notified().await;
    assert!(
        r26_cache
            .set_checked(
                k_same_race,
                &"winner-B".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    release_a_before_eval.notify_one();
    let write_a_ok = write_a_task.await.unwrap();
    assert!(!write_a_ok, "superseded same-instance writer A must abort");
    assert_eq!(
        r26_cache.get_l1::<String>(k_same_race).as_deref(),
        Some("winner-B")
    );
    let rkey_same_race = r26_cache
        .resolve_redis_key_checked(k_same_race, &["dash:"])
        .await
        .unwrap();
    let same_race_redis: Option<String> = redis::cmd("GET")
        .arg(&rkey_same_race)
        .query_async(&mut r21_conn)
        .await
        .unwrap();
    assert_eq!(same_race_redis.as_deref(), Some("\"winner-B\""));

    let rep_b_r30 = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url.clone()),
            key_prefix: r26_cache.key_prefix.clone(),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let k_xrep_race = "dash:r30_cross_replica_set_race";
    let xrep_c = Arc::clone(&r26_cache);
    let xrep_paused = Arc::new(tokio::sync::Notify::new());
    let xrep_release = Arc::new(tokio::sync::Notify::new());
    let xrep_paused_sig = Arc::clone(&xrep_paused);
    let xrep_release_sig = Arc::clone(&xrep_release);
    let xrep_a_task = tokio::spawn(async move {
        xrep_c
            .set_checked_with_all_hooks(
                k_xrep_race,
                &"xrep-old-A".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    xrep_paused_sig.notify_one();
                    xrep_release_sig.notified().await;
                },
                || async {},
            )
            .await
    });
    xrep_paused.notified().await;
    assert!(
        rep_b_r30
            .set_checked(
                k_xrep_race,
                &"xrep-winner-B".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
            )
            .await
    );
    // While losing replica A's CAS is still pending, A's L1 must not expose "xrep-old-A" and reads converge to B.
    assert!(
        r26_cache.get_l1::<String>(k_xrep_race).is_none(),
        "losing replica A must not publish uncommitted value to L1 while CAS is pending"
    );
    assert_eq!(
        r26_cache
            .get::<String>(k_xrep_race, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("xrep-winner-B")
    );
    xrep_release.notify_one();
    let xrep_a_ok = xrep_a_task.await.unwrap();
    assert!(
        !xrep_a_ok,
        "stale cross-replica writer A must fail SET_IF_GEN_LUA after B incremented gen"
    );
    assert!(
        r26_cache.get_l1::<String>(k_xrep_race).is_none(),
        "stale replica A must evict its unconfirmed L1 entry"
    );
    assert_eq!(
        rep_b_r30.get_l1::<String>(k_xrep_race).as_deref(),
        Some("xrep-winner-B")
    );
    let rkey_xrep_race = rep_b_r30
        .resolve_redis_key_checked(k_xrep_race, &["dash:"])
        .await
        .unwrap();
    let xrep_race_redis: Option<String> = redis::cmd("GET")
        .arg(&rkey_xrep_race)
        .query_async(&mut r21_conn)
        .await
        .unwrap();
    assert_eq!(xrep_race_redis.as_deref(), Some("\"xrep-winner-B\""));
    assert_eq!(
        r26_cache
            .get::<String>(k_xrep_race, &["dash:"], Duration::from_secs(30))
            .await
            .as_deref(),
        Some("xrep-winner-B")
    );

    // 15g (Round-32): Warm-L1 superseded CAS success evicts stale pre-write L1 without touching newer publications.
    // Subcase 1: A wins Redis and pauses after_redis_set -> B fails CAS first -> A exits and evicts "old_v0".
    {
        let k_warm1 = "dash:r32_warm_l1_b_fail_then_a";
        assert!(
            r26_cache
                .set_checked(
                    k_warm1,
                    &"old_v0".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        assert_eq!(
            r26_cache.get_l1::<String>(k_warm1).as_deref(),
            Some("old_v0")
        );
        let a_paused = Arc::new(tokio::sync::Notify::new());
        let a_release = Arc::new(tokio::sync::Notify::new());
        let a_paused_sig = Arc::clone(&a_paused);
        let a_release_sig = Arc::clone(&a_release);
        let c_a = Arc::clone(&r26_cache);
        let t_a = tokio::spawn(async move {
            c_a.set_checked_with_all_hooks(
                k_warm1,
                &"new_vA".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async {},
                || async move {
                    a_paused_sig.notify_one();
                    a_release_sig.notified().await;
                },
            )
            .await
        });
        a_paused.notified().await;

        let mut bump_conn = r26_cache.redis_connection().unwrap();
        let gen_key = format!("{}gen:{}", r26_cache.key_prefix, k_warm1);
        let b_ok = r26_cache
            .set_checked_with_all_hooks(
                k_warm1,
                &"failed_vB".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let _: i64 = redis::cmd("INCR")
                        .arg(&gen_key)
                        .query_async(&mut bump_conn)
                        .await
                        .unwrap();
                },
                || async {},
            )
            .await;
        assert!(!b_ok, "writer B CAS must fail after gen bump");
        a_release.notify_one();
        assert!(t_a.await.unwrap(), "writer A succeeded in Redis");
        assert!(
            r26_cache.get_l1::<String>(k_warm1).is_none(),
            "superseded writer A must evict stale warm L1 entry old_v0"
        );
        assert!(r26_cache.active_set_owners.is_empty());
        assert!(r26_cache.active_set_counts.is_empty());
        assert_eq!(
            r26_cache
                .get::<String>(k_warm1, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("new_vA")
        );
    }

    // Subcase 2: A wins Redis and pauses after_redis_set -> B claims ownership and pauses before_eval
    // -> A finishes first -> B fails CAS.
    {
        let k_warm2 = "dash:r32_warm_l1_a_then_b_fail";
        assert!(
            r26_cache
                .set_checked(
                    k_warm2,
                    &"old_v0".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        let a_paused = Arc::new(tokio::sync::Notify::new());
        let a_release = Arc::new(tokio::sync::Notify::new());
        let a_paused_sig = Arc::clone(&a_paused);
        let a_release_sig = Arc::clone(&a_release);
        let c_a = Arc::clone(&r26_cache);
        let t_a = tokio::spawn(async move {
            c_a.set_checked_with_all_hooks(
                k_warm2,
                &"new_vA".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async {},
                || async move {
                    a_paused_sig.notify_one();
                    a_release_sig.notified().await;
                },
            )
            .await
        });
        a_paused.notified().await;

        let b_paused = Arc::new(tokio::sync::Notify::new());
        let b_release = Arc::new(tokio::sync::Notify::new());
        let b_paused_sig = Arc::clone(&b_paused);
        let b_release_sig = Arc::clone(&b_release);
        let c_b = Arc::clone(&r26_cache);
        let gen_key = format!("{}gen:{}", r26_cache.key_prefix, k_warm2);
        let mut bump_conn = r26_cache.redis_connection().unwrap();
        let t_b = tokio::spawn(async move {
            c_b.set_checked_with_all_hooks(
                k_warm2,
                &"failed_vB".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async move {
                    let _: i64 = redis::cmd("INCR")
                        .arg(&gen_key)
                        .query_async(&mut bump_conn)
                        .await
                        .unwrap();
                    b_paused_sig.notify_one();
                    b_release_sig.notified().await;
                },
                || async {},
            )
            .await
        });
        b_paused.notified().await;

        a_release.notify_one();
        assert!(t_a.await.unwrap());
        assert!(
            r26_cache.get_l1::<String>(k_warm2).is_none(),
            "stale warm L1 old_v0 must be evicted when A finishes while B is in flight"
        );
        b_release.notify_one();
        assert!(!t_b.await.unwrap());
        assert!(r26_cache.get_l1::<String>(k_warm2).is_none());
        assert!(r26_cache.active_set_owners.is_empty());
        assert!(r26_cache.active_set_counts.is_empty());
        assert_eq!(
            r26_cache
                .get::<String>(k_warm2, &["dash:"], Duration::from_secs(30))
                .await
                .as_deref(),
            Some("new_vA")
        );
    }

    // Subcase 3: Newer publication preservation: A finishes superseded after B already published "newer_vB" to L1.
    {
        let k_pres = "dash:r32_warm_l1_preserve_newer";
        assert!(
            r26_cache
                .set_checked(
                    k_pres,
                    &"old_v0".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        let a_paused = Arc::new(tokio::sync::Notify::new());
        let a_release = Arc::new(tokio::sync::Notify::new());
        let a_paused_sig = Arc::clone(&a_paused);
        let a_release_sig = Arc::clone(&a_release);
        let c_a = Arc::clone(&r26_cache);
        let t_a = tokio::spawn(async move {
            c_a.set_checked_with_all_hooks(
                k_pres,
                &"new_vA".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async {},
                || async move {
                    a_paused_sig.notify_one();
                    a_release_sig.notified().await;
                },
            )
            .await
        });
        a_paused.notified().await;
        assert!(
            r26_cache
                .set_checked(
                    k_pres,
                    &"newer_vB".to_string(),
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    &["dash:"],
                )
                .await
        );
        assert_eq!(
            r26_cache.get_l1::<String>(k_pres).as_deref(),
            Some("newer_vB")
        );
        a_release.notify_one();
        assert!(t_a.await.unwrap());
        assert_eq!(
            r26_cache.get_l1::<String>(k_pres).as_deref(),
            Some("newer_vB"),
            "superseded writer A must not evict newer writer B's L1 entry"
        );
        assert!(r26_cache.active_set_owners.is_empty());
        assert!(r26_cache.active_set_counts.is_empty());
    }

    // Subcase 4 (Round 36): Ambiguous Redis eval (`None` after commit) evicts stale warm L1 entry
    // while preserving any newer local write published concurrently during the in-flight EVAL,
    // across both unguarded `set` and guarded `set_checked_if_epoch_and_gen`.
    {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::sync::Mutex as TokioMutex;

        async fn read_resp_cmd(
            reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
        ) -> Option<Vec<String>> {
            let mut line = String::new();
            if reader.read_line(&mut line).await.ok()? == 0 {
                return None;
            }
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if let Some(cnt_str) = trimmed.strip_prefix('*') {
                let cnt = cnt_str.parse::<usize>().ok()?;
                let mut args = Vec::with_capacity(cnt);
                for _ in 0..cnt {
                    let mut len_line = String::new();
                    if reader.read_line(&mut len_line).await.ok()? == 0 {
                        return None;
                    }
                    let len = len_line
                        .trim_end_matches(&['\r', '\n'][..])
                        .strip_prefix('$')?
                        .parse::<isize>()
                        .ok()?;
                    if len < 0 {
                        args.push(String::new());
                        continue;
                    }
                    let mut buf = vec![0u8; len as usize + 2];
                    reader.read_exact(&mut buf).await.ok()?;
                    buf.truncate(len as usize);
                    args.push(String::from_utf8_lossy(&buf).into_owned());
                }
                Some(args)
            } else {
                Some(trimmed.split_whitespace().map(ToOwned::to_owned).collect())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        type OnEvalHook = Arc<TokioMutex<Option<(Arc<GatewayCache>, String, String)>>>;
        let on_eval_cache: OnEvalHook = Arc::new(TokioMutex::new(None));
        let on_eval_hook = Arc::clone(&on_eval_cache);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let on_eval_hook = Arc::clone(&on_eval_hook);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    while let Some(args) = read_resp_cmd(&mut reader).await {
                        let cmd = args
                            .first()
                            .map(|s| s.to_ascii_uppercase())
                            .unwrap_or_default();
                        match cmd.as_str() {
                            "PING" => {
                                if w.write_all(b"+PONG\r\n").await.is_err() {
                                    break;
                                }
                            }
                            "CLIENT" => {
                                if w.write_all(b"+OK\r\n").await.is_err() {
                                    break;
                                }
                            }
                            "MGET" => {
                                if w.write_all(b"*2\r\n$-1\r\n$-1\r\n").await.is_err() {
                                    break;
                                }
                            }
                            "GET" => {
                                if w.write_all(b"$-1\r\n").await.is_err() {
                                    break;
                                }
                            }
                            "EVAL" | "EVALSHA" => {
                                if let Some((target_cache, target_key, val_json)) =
                                    on_eval_hook.lock().await.take()
                                {
                                    target_cache.set_l1_raw(
                                        &target_key,
                                        val_json,
                                        Duration::from_secs(30),
                                    );
                                }
                                // Drop connection without replying to simulate ambiguous write
                                // after EVAL reached Redis (bb8 retries with Err/None).
                                drop(w);
                                break;
                            }
                            _ => {
                                if w.write_all(b"+OK\r\n").await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let amb_cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                redis_url: Some(format!("redis://{addr}")),
                key_prefix: format!("amb_test_{}:", std::process::id()),
                circuit_failure_threshold: 100,
                ..Default::default()
            })
            .await,
        );
        assert!(amb_cache.has_redis());

        // (a) Unguarded set: ambiguous Redis eval evicts pre-write warm L1 entry.
        let k_amb_stale = "dash:r36_ambiguous_evict_warm";
        amb_cache.set_l1_raw(
            k_amb_stale,
            serde_json::to_string(&"warm_old".to_string()).unwrap(),
            Duration::from_secs(30),
        );
        assert_eq!(
            amb_cache.get_l1::<String>(k_amb_stale).as_deref(),
            Some("warm_old")
        );
        let did_amb = amb_cache
            .set_checked_with_all_hooks(
                k_amb_stale,
                &"ambiguous_v1".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async {},
                || async {},
            )
            .await;
        assert!(!did_amb);
        assert!(
            amb_cache.get_l1::<String>(k_amb_stale).is_none(),
            "ambiguous Redis result must evict pre-write warm L1 entry"
        );

        // (b) Unguarded set: concurrent newer local write arriving while EVAL is in flight is preserved.
        let k_amb_newer = "dash:r36_ambiguous_preserve_newer";
        amb_cache.set_l1_raw(
            k_amb_newer,
            serde_json::to_string(&"warm_old".to_string()).unwrap(),
            Duration::from_secs(30),
        );
        *on_eval_cache.lock().await = Some((
            Arc::clone(&amb_cache),
            k_amb_newer.to_string(),
            serde_json::to_string(&"newer_local_v2".to_string()).unwrap(),
        ));
        let did_amb2 = amb_cache
            .set_checked_with_all_hooks(
                k_amb_newer,
                &"ambiguous_v1".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                || async {},
                || async {},
                || async {},
            )
            .await;
        assert!(!did_amb2);
        assert_eq!(
            amb_cache.get_l1::<String>(k_amb_newer).as_deref(),
            Some("newer_local_v2"),
            "ambiguous Redis result must NOT evict newer local write"
        );

        // (c) Guarded set_checked_if_epoch_and_gen: evicts stale warm L1 entry while preserving newer local write.
        let k_guard_stale = "dash:r36_guarded_amb_evict_warm";
        let ver_stale = amb_cache
            .read_key_version(k_guard_stale, &["dash:"])
            .await
            .unwrap();
        let ep_stale = amb_cache.invalidate_epoch.load(Ordering::Acquire);
        amb_cache.set_l1_raw(
            k_guard_stale,
            serde_json::to_string(&"warm_old".to_string()).unwrap(),
            Duration::from_secs(30),
        );
        let out_stale = amb_cache
            .set_checked_if_epoch_and_gen(
                k_guard_stale,
                &"ambiguous_v1".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                ep_stale,
                Some(&ver_stale),
            )
            .await;
        assert_eq!(out_stale, CheckedSetOutcome::RedisUnavailable);
        assert!(
            amb_cache.get_l1::<String>(k_guard_stale).is_none(),
            "ambiguous guarded Redis result must evict pre-write warm L1 entry"
        );

        let k_guard_newer = "dash:r36_guarded_amb_preserve_newer";
        let ver_newer = amb_cache
            .read_key_version(k_guard_newer, &["dash:"])
            .await
            .unwrap();
        let ep_newer = amb_cache.invalidate_epoch.load(Ordering::Acquire);
        amb_cache.set_l1_raw(
            k_guard_newer,
            serde_json::to_string(&"warm_old".to_string()).unwrap(),
            Duration::from_secs(30),
        );
        *on_eval_cache.lock().await = Some((
            Arc::clone(&amb_cache),
            k_guard_newer.to_string(),
            serde_json::to_string(&"newer_local_v2".to_string()).unwrap(),
        ));
        let out_newer = amb_cache
            .set_checked_if_epoch_and_gen(
                k_guard_newer,
                &"ambiguous_v1".to_string(),
                Duration::from_secs(30),
                Duration::from_secs(30),
                &["dash:"],
                ep_newer,
                Some(&ver_newer),
            )
            .await;
        assert_eq!(out_newer, CheckedSetOutcome::RedisUnavailable);
        assert_eq!(
            amb_cache.get_l1::<String>(k_guard_newer).as_deref(),
            Some("newer_local_v2"),
            "ambiguous guarded Redis result must NOT evict newer local write"
        );

        assert!(amb_cache.active_set_owners.is_empty());
        assert!(amb_cache.active_set_counts.is_empty());
        srv.abort();
    }
}
