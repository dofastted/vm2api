use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use vm2_jscompat::json;
use vm2_jscompat::string::{lossy, w};
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, MsClock, PolicyOptions};
use vm2_review::jev::config::{JevConfig, PatchOutcome, apply_jev_patch, read_jev_config};
use vm2_review::jev::health::{ErrorClass, JudgeTarget};
use vm2_review::jev::http::{JudgeFuture, JudgeReply, JudgeRequest, JudgeTransport};
use vm2_review::jev::usage::{JevUsageEvent, JevUsageSink, NoUsageSink, ProbeAttempt, ProbeFuture};

struct ManualClock(AtomicI64);

impl MsClock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Judge {
    first: u16,
    calls: AtomicUsize,
    last_target: parking_lot::Mutex<(String, String)>,
    bodies: parking_lot::Mutex<Vec<serde_json::Value>>,
}

impl JudgeTransport for Judge {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        *self.last_target.lock() = (req.url, req.api_key);
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        self.bodies
            .lock()
            .push(serde_json::from_slice(&req.body).unwrap());
        let first = self.first;
        Box::pin(async move {
            if n == 0 {
                return Ok(JudgeReply::Status {
                    retry_after_ms: None,
                    status: first,
                    outcome: "http_error",
                });
            }
            let payload: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let answers: serde_json::Map<_, _> = payload["questions"]
                .as_object()
                .unwrap()
                .keys()
                .map(|id| (id.clone(), serde_json::json!({"type": "noul", "noul": 0.9})))
                .collect();
            Ok(JudgeReply::Ok {
                status: 200,
                body: serde_json::to_vec(&serde_json::json!({ "answers": answers })).unwrap(),
                request_id: Some(format!("judge-{n}")),
            })
        })
    }
}

const KEY: &str = "sk-judge-test-1";

fn setup(first: u16) -> (JevClient, Arc<Judge>, Arc<ManualClock>, json::Value) {
    setup_with_sink(first, Arc::new(NoUsageSink))
}

fn setup_with_sink(
    first: u16,
    sink: Arc<dyn JevUsageSink>,
) -> (JevClient, Arc<Judge>, Arc<ManualClock>, json::Value) {
    let judge = Arc::new(Judge {
        first,
        calls: AtomicUsize::new(0),
        last_target: parking_lot::Mutex::default(),
        bodies: parking_lot::Mutex::default(),
    });
    let clock = Arc::new(ManualClock(AtomicI64::new(1_700_000_000_000)));
    let client = JevClient::new(
        Arc::new(JevBuiltins::fallback_graceful()),
        judge.clone(),
        sink,
        FailureWatch::new(),
        clock.clone(),
        ClientOptions::default(),
    );
    let cfg = json::parse(&format!(
        r#"{{"enabled":true,"fail_open":true,"base_url":"https://judge.example","api_keys":["{KEY}"],"dedup_sec":0}}"#
    ))
    .unwrap();
    client.configure(&JevConfig::from_raw(client.builtins(), Some(&cfg)), true);
    (client, judge, clock, cfg)
}

struct FirstProbeFault {
    panic: bool,
    calls: AtomicUsize,
}

impl JevUsageSink for FirstProbeFault {
    fn record(&self, _: JevUsageEvent) -> Result<(), String> {
        Ok(())
    }

    fn probe_once<'a>(
        &'a self,
        fp: &'a str,
        scope: &'a str,
        since: &'a str,
        attempt: ProbeAttempt<'a>,
    ) -> ProbeFuture<'a> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Box::pin(async move {
                assert!(!self.panic, "injected probe panic");
                Err("injected coordination outage".into())
            });
        }
        NoUsageSink.probe_once(fp, scope, since, attempt)
    }
}

#[tokio::test]
async fn recovery_survives_a_panicking_probe_without_reconfigure() {
    let sink = Arc::new(FirstProbeFault {
        panic: true,
        calls: AtomicUsize::new(0),
    });
    let (client, judge, clock, cfg) = setup_with_sink(529, sink.clone());
    let cfg = save(&client, &cfg, r#"{"auto_probe":true}"#);
    client.classify_raw(&w("before"), Some(&cfg), None).await;
    clock.0.fetch_add(40_000, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);
    clock.0.fetch_add(3_600_000, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let v = client.classify_raw(&w("after"), Some(&cfg), None).await;
    assert_eq!(v.judge_request_id.as_deref(), Some("judge-2"));
    assert_eq!(judge.calls.load(Ordering::SeqCst), 3);
}

#[test]
fn recovery_dead_runtime_does_not_make_timed_pauses_permanent() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (client, clock) = rt.block_on(async {
        let (client, _, clock, cfg) = setup(529);
        let cfg = save(&client, &cfg, r#"{"auto_probe":true}"#);
        client.classify_raw(&w("before"), Some(&cfg), None).await;
        (client, clock)
    });
    drop(rt);
    let now = clock.now_ms();
    assert_eq!(
        client.health().snapshot_at(now)[0].retired_reason,
        Some(529)
    );
    assert_eq!(
        client.health().snapshot_at(now + 3_600_000)[0].retired_reason,
        None
    );
}

#[tokio::test]
async fn recovery_coordination_failure_does_not_extend_the_business_cooldown() {
    let sink = Arc::new(FirstProbeFault {
        panic: false,
        calls: AtomicUsize::new(0),
    });
    let (client, judge, clock, cfg) = setup_with_sink(429, sink.clone());
    let cfg = save(&client, &cfg, r#"{"auto_probe":true,"fail_open":false}"#);
    assert!(
        client
            .classify_raw(&w("before"), Some(&cfg), None)
            .await
            .is_block()
    );
    clock.0.fetch_add(40_000, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        judge.calls.load(Ordering::SeqCst),
        1,
        "no uncoordinated probe"
    );
    let snap = client.health().snapshot_at(clock.now_ms()).remove(0);
    assert_eq!(snap.last_probe_success_at_ms, None);
    let v = client.classify_raw(&w("after"), Some(&cfg), None).await;
    assert_eq!(
        v.judge_request_id.as_deref(),
        Some("judge-1"),
        "retry after outage: {:?}",
        snap.seconds_left
    );
    assert_eq!(client.health().fail_open_count(), 0);
}

#[tokio::test]
async fn recovery_recording_error_cannot_discard_a_probe_401() {
    struct RecordingFailure;
    impl JevUsageSink for RecordingFailure {
        fn record(&self, _: JevUsageEvent) -> Result<(), String> {
            Err("injected storage error".into())
        }
    }
    let (client, judge, clock, cfg) = setup_with_sink(401, Arc::new(RecordingFailure));
    let _ = save(&client, &cfg, r#"{"auto_probe":true}"#);
    let target = JudgeTarget {
        url: "https://judge.example/v1/systemone".into(),
        api_key: KEY.into(),
    };
    client.health().mark_retired(&target, 529, clock.now_ms());
    clock.0.fetch_add(40_000, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        client
            .health()
            .retired_status_at(&target, clock.now_ms() + 3_600_000),
        Some(401)
    );
}

#[tokio::test]
async fn recovery_caps_huge_retry_after_including_http_dates() {
    use std::time::{Duration, UNIX_EPOCH};
    let (client, _, clock, cfg) = setup(529);
    let _ = save(&client, &cfg, r#"{"auto_probe":true}"#);
    let target = JudgeTarget {
        url: "https://judge.example/v1/systemone".into(),
        api_key: KEY.into(),
    };
    let start = clock.now_ms();
    for raw in ["31536000", "Sun, 01 Jan 2040 00:00:00 GMT"] {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", raw.parse().unwrap());
        let delay = vm2_review::jev::http::retry_after_ms(
            &headers,
            UNIX_EPOCH + Duration::from_millis(start as u64),
        );
        assert!(delay.is_some());
        client.health().pause_for(&target, 529, start, delay);
        let until = client.health().snapshot_at(start)[0]
            .next_retry_at_ms
            .unwrap();
        assert!(
            (3_600_000..3_603_000).contains(&(until - start)),
            "{raw}: {} ms",
            until - start
        );
        client.health().clear_retired(&target);
    }
}

#[tokio::test]
async fn idle_529_probes_once_then_reviews_the_next_business_request() {
    let (client, judge, clock, cfg) = setup(529);
    let cfg = save(
        &client,
        &cfg,
        r#"{"auto_probe":true,"safety_instruction":"private-rule"}"#,
    );
    let first = client
        .classify_raw(&w("first-private-document"), Some(&cfg), None)
        .await;
    assert!(first.is_pass());
    assert_eq!(first.reason(), Some(w("unavailable").as_slice()));
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);
    clock.0.fetch_add(40_000, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(1250)).await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 2, "idle recovery probe");
    let health = client.health().snapshot_at(clock.now_ms());
    assert_eq!(health[0].last_probe_success_at_ms, Some(clock.now_ms()));
    assert_eq!(health[0].last_business_success_at_ms, None);
    assert_eq!(health[0].next_retry_at_ms, None);
    assert_eq!(client.health().fail_open_count(), 1);
    let probe = judge.bodies.lock()[1].clone();
    assert_eq!(probe["questions"].as_object().unwrap().len(), 1);
    assert!(!probe.to_string().contains("private"));
    clock.0.fetch_add(1_000, Ordering::SeqCst);
    let reviewed = client
        .classify_raw(&w("next-private-document"), Some(&cfg), None)
        .await;
    assert_eq!(reviewed.reason(), Some(w("safe").as_slice()));
    assert_eq!(reviewed.judge_request_id.as_deref(), Some("judge-2"));
    let health = client.health().snapshot_at(clock.now_ms());
    assert_eq!(health[0].last_business_success_at_ms, Some(clock.now_ms()));
    assert_eq!(
        health[0].last_probe_success_at_ms,
        Some(clock.now_ms() - 1000)
    );
    assert_eq!(judge.calls.load(Ordering::SeqCst), 3);
    assert!(
        judge.bodies.lock()[2]["state"]
            .as_str()
            .unwrap()
            .contains("next-private-document")
    );
}

#[test]
fn retry_after_requires_a_single_delay_or_future_http_date() {
    use std::time::{Duration, UNIX_EPOCH};
    use vm2_review::jev::http::retry_after_ms;
    let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut headers = reqwest::header::HeaderMap::new();
    for (value, expected) in [
        ("61", Some(61_000)),
        ("0", Some(0)),
        ("-1", None),
        ("1.2", None),
        ("+1", None),
        ("999999999999", None),
        ("99999999999999999999", None),
        ("Tue, 14 Nov 2023 22:14:20 GMT", Some(60_000)),
        ("Tue, 14 Nov 2023 22:12:20 GMT", None),
    ] {
        headers.insert("retry-after", value.parse().unwrap());
        assert_eq!(retry_after_ms(&headers, now), expected, "{value}");
    }
    headers.append("retry-after", "5".parse().unwrap());
    assert_eq!(retry_after_ms(&headers, now), None);
}

#[tokio::test]
async fn http_retry_after_reaches_the_worker_and_empty_scores_do_not_resume() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vm2_review::jev::http::ReqwestTransport;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for status in [
            "529 Overloaded\r\nRetry-After: 90",
            "200 OK",
            "401 Unauthorized",
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 8192];
            let mut request = String::new();
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                assert_ne!(n, 0);
                request.push_str(&String::from_utf8_lossy(&buf[..n]));
                if let Some((_, body)) = request.split_once("\r\n\r\n")
                    && serde_json::from_str::<serde_json::Value>(body).is_ok()
                {
                    break;
                }
            }
            assert!(request.starts_with("POST /v1/systemone "));
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}");
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let start = 1_700_000_000_000;
    let clock = Arc::new(ManualClock(AtomicI64::new(start)));
    let client = JevClient::new(
        Arc::new(JevBuiltins::fallback_graceful()),
        Arc::new(ReqwestTransport::new().unwrap()),
        Arc::new(NoUsageSink),
        FailureWatch::new(),
        clock.clone(),
        ClientOptions::default(),
    );
    let raw = json::parse(&format!(
        r#"{{"enabled":true,"auto_probe":true,"base_url":"http://{addr}","api_keys":["{KEY}"]}}"#
    ))
    .unwrap();
    client.configure(&JevConfig::from_raw(client.builtins(), Some(&raw)), true);
    let _ = client.classify_raw(&w("local"), Some(&raw), None).await;
    let snapshot = || client.health().snapshot_at(clock.now_ms()).remove(0);
    let due = snapshot().next_retry_at_ms.unwrap();
    assert!((90_000..93_000).contains(&(due - start)));
    clock.0.store(due, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(3), async {
        while snapshot().next_retry_at_ms == Some(due) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let after_invalid = snapshot();
    assert!(after_invalid.last_probe_success_at_ms.is_none());
    assert!(after_invalid.last_business_success_at_ms.is_none());
    let next = after_invalid.next_retry_at_ms.unwrap();
    assert!((60_000..63_000).contains(&(next - due)));
    clock.0.store(next, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while snapshot().retired_reason != Some(401) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(snapshot().next_retry_at_ms.is_none());
}

#[tokio::test]
async fn retry_after_does_not_change_fail_closed_and_auth_is_never_probed() {
    let (client, judge, clock, cfg) = setup(429);
    let cfg = save(&client, &cfg, r#"{"auto_probe":true,"fail_open":false}"#);
    let target = JudgeTarget {
        url: "https://judge.example/v1/systemone".into(),
        api_key: KEY.into(),
    };
    let now = clock.now_ms();
    client.health().pause_for(&target, 429, now, Some(90_000));
    client
        .health()
        .record_success_at(&target, std::time::Duration::from_millis(100), now + 1);
    let until = client.health().snapshot_at(now)[0]
        .next_retry_at_ms
        .unwrap();
    assert!((90_000..93_000).contains(&(until - now)));
    clock.0.fetch_add(89_999, Ordering::SeqCst);
    assert!(
        client
            .classify_raw(&w("test"), Some(&cfg), None)
            .await
            .is_block()
    );
    assert_eq!(client.health().fail_open_count(), 0);
    client.health().mark_retired(&target, 401, clock.now_ms());
    clock.0.fetch_add(1_000_000, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(750)).await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        client.health().retired_status_at(&target, clock.now_ms()),
        Some(401)
    );
}

#[tokio::test]
async fn a_cached_or_shadow_verdict_does_not_confirm_business_recovery() {
    let (client, judge, clock, cfg) = setup(529);
    let cfg = save(&client, &cfg, r#"{"dedup_sec":60}"#);
    let config = JevConfig::from_normalized(&cfg);
    assert!(!config.auto_probe);
    let shadow = PolicyOptions {
        observation_only: true,
        ..Default::default()
    };
    let _ = client.classify(&w("shadow-one"), &config, &shadow).await;
    let _ = client.classify(&w("shadow-two"), &config, &shadow).await;
    assert_eq!(client.health().fail_open_count(), 0);
    assert_eq!(
        client.health().snapshot_at(clock.now_ms())[0].last_business_success_at_ms,
        None
    );
    let now = clock.now_ms();
    let _ = client.classify_raw(&w("cached"), Some(&cfg), None).await;
    clock.0.fetch_add(1000, Ordering::SeqCst);
    let _ = client.classify_raw(&w("cached"), Some(&cfg), None).await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        client.health().snapshot_at(clock.now_ms())[0].last_business_success_at_ms,
        Some(now)
    );
}

#[tokio::test]
async fn a_429_cools_the_key_down_then_it_is_used_again() {
    let (client, judge, clock, cfg) = setup(429);
    let first = client.classify_raw(&w("hello one"), Some(&cfg), None).await;
    assert_eq!(first.reason(), Some(w("unavailable").as_slice()));
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);

    let cooling = client.classify_raw(&w("hello two"), Some(&cfg), None).await;
    assert_eq!(cooling.detail(), Some(w("上游限流，冷却中").as_slice()));
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);

    clock.0.fetch_add(30_001, Ordering::SeqCst);
    let reviewed = client
        .classify_raw(&w("hello three"), Some(&cfg), None)
        .await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 2);
    assert_eq!(reviewed.reason(), Some(w("safe").as_slice()));
}

#[tokio::test]
async fn a_401_pause_holds_until_the_panel_resumes_the_key() {
    let (client, judge, clock, cfg) = setup(401);
    client.classify_raw(&w("hello one"), Some(&cfg), None).await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);

    let target = JudgeTarget {
        url: "https://judge.example/v1/systemone".into(),
        api_key: KEY.into(),
    };
    let now = clock.now_ms();
    let latency = std::time::Duration::from_millis(5);
    client.health().record_success_at(&target, latency, now);
    let late_429 = ErrorClass::Http(429);
    client
        .health()
        .record_failure_at(&target, late_429, latency, false, now);

    clock.0.fetch_add(3_600_000, Ordering::SeqCst);
    let paused = client.classify_raw(&w("hello two"), Some(&cfg), None).await;
    assert_eq!(paused.detail(), Some(w("密钥失效").as_slice()));
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);

    let fingerprint = JudgeTarget {
        url: String::new(),
        api_key: KEY.into(),
    }
    .fingerprint();
    let config = JevConfig::from_raw(client.builtins(), Some(&cfg));
    assert_eq!(client.resume(&config, ""), vec![fingerprint]);
    let reviewed = client
        .classify_raw(&w("hello three"), Some(&cfg), None)
        .await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 2);
    assert_eq!(reviewed.reason(), Some(w("safe").as_slice()));
}

fn save(client: &JevClient, current: &json::Value, body: &str) -> json::Value {
    let PatchOutcome::Applied {
        stored,
        public,
        api_keys_changed,
    } = apply_jev_patch(
        client.builtins(),
        Some(current),
        &json::parse(body).unwrap(),
    )
    else {
        panic!("expected settings update to apply")
    };
    assert!(!lossy(&json::stringify(&public)).contains("sk-judge-test-"));
    client.configure(&JevConfig::from_normalized(&stored), api_keys_changed);
    read_jev_config(client.builtins(), Some(&stored))
}

#[tokio::test]
async fn saving_timeout_with_unchanged_endpoint_keeps_auth_and_rate_limit_pauses() {
    for status in [401, 429, 529] {
        let (client, judge, _, cfg) = setup(status);
        client
            .classify_raw(&w("before save"), Some(&cfg), None)
            .await;
        let saved = save(
            &client,
            &cfg,
            r#"{"timeout_ms":4500,"base_url":"https://judge.example","endpoints":[{"base_url":"https://judge.example","from_base_url":"https://judge.example"}]}"#,
        );
        let config = JevConfig::from_normalized(&saved);
        assert_eq!(config.timeout_ms, 4500);
        client
            .classify_raw(&w("after save"), Some(&saved), None)
            .await;
        assert_eq!(judge.calls.load(Ordering::SeqCst), 1, "status {status}");
        assert_eq!(client.resume(&config, "").len(), 1);
        client
            .classify_raw(&w("after resume"), Some(&saved), None)
            .await;
        assert_eq!(judge.calls.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn editing_another_endpoint_preserves_the_first_keys_pause() {
    for status in [401, 429, 529] {
        let (client, judge, clock, cfg) = setup(status);
        let mut saved = save(
            &client,
            &cfg,
            r#"{"endpoints":[{"base_url":"https://judge.example"},{"base_url":"https://b.example","api_keys":["sk-judge-test-2"]}]}"#,
        );
        client
            .classify_raw(&w("first review"), Some(&saved), None)
            .await;
        let first = JudgeTarget {
            url: "https://judge.example/v1/systemone".into(),
            api_key: KEY.into(),
        };
        let pause = || client.health().retired_status_at(&first, clock.now_ms());
        assert_eq!(pause(), Some(status));
        for (text, keys, expected_key) in [
            ("after clearing B", vec![], ""),
            (
                "after replacing B",
                vec!["sk-judge-test-3"],
                "sk-judge-test-3",
            ),
        ] {
            let patch = serde_json::json!({"endpoints": [
                {"base_url":"https://judge.example", "from_base_url":"https://judge.example"},
                {"base_url":"https://b.example", "from_base_url":"https://b.example", "api_keys":keys, "append":false}
            ]});
            saved = save(&client, &saved, &patch.to_string());
            assert_eq!(pause(), Some(status));
            client.classify_raw(&w(text), Some(&saved), None).await;
            assert_eq!(
                *judge.last_target.lock(),
                ("https://b.example/v1/systemone".into(), expected_key.into())
            );
        }
        let config = JevConfig::from_normalized(&saved);
        let fp = first.fingerprint();
        assert_eq!(client.resume(&config, &fp), vec![fp]);
        assert_eq!(pause(), None);
    }
}

#[tokio::test]
async fn a_keyless_secondary_endpoint_receives_its_own_unauthenticated_request() {
    let (client, judge, _, cfg) = setup(429);
    let saved = save(
        &client,
        &cfg,
        r#"{"endpoints":[{"base_url":"https://a.example","api_keys":["sk-judge-test-2"]},{"base_url":"https://b.example","api_keys":[]}]}"#,
    );
    client
        .classify_raw(&w("try both"), Some(&saved), None)
        .await;
    assert_eq!(judge.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *judge.last_target.lock(),
        ("https://b.example/v1/systemone".into(), String::new())
    );
}

#[test]
fn jev_only_exemption_round_trips_and_clears_without_rearming_judges() {
    let builtins = JevBuiltins::fallback_graceful();
    let mut current = None;
    for (patch, expected) in [
        ("{}", ""),
        (r#"{"jev_only_api_key_id":"key-a"}"#, "key-a"),
        (r#"{"expand_base64":false}"#, "key-a"),
        (r#"{"jev_only_api_key_id":""}"#, ""),
    ] {
        let PatchOutcome::Applied {
            stored,
            public,
            api_keys_changed,
        } = apply_jev_patch(&builtins, current.as_ref(), &json::parse(patch).unwrap())
        else {
            panic!("valid setting rejected")
        };
        assert!(!api_keys_changed);
        for config in [&stored, &public] {
            assert_eq!(
                config
                    .get_str("jev_only_api_key_id")
                    .map(lossy)
                    .unwrap_or_default(),
                expected
            );
        }
        current = Some(stored);
    }
}

#[test]
fn the_settings_page_replaces_a_key_through_endpoints() {
    let builtins = JevBuiltins::fallback_graceful();
    let raw = json::parse(&format!(
        r#"{{"base_url":"https://judge.example","api_keys":["{KEY}"]}}"#
    ))
    .unwrap();
    let saved = read_jev_config(&builtins, Some(&raw));
    let keys_after = |body: &str| {
        let PatchOutcome::Applied {
            stored,
            api_keys_changed,
            ..
        } = apply_jev_patch(&builtins, Some(&saved), &json::parse(body).unwrap())
        else {
            panic!("expected {body} to apply")
        };
        (
            json::stringify(stored.get("api_keys").unwrap()),
            api_keys_changed,
        )
    };

    let (keys, changed) = keys_after(
        r#"{"base_url":"https://judge.example","endpoints":[{"base_url":"https://judge.example","from_base_url":"https://judge.example","api_keys":["sk-judge-test-2"],"append":false},{"base_url":"https://judge-2.example","api_keys":["sk-judge-test-3"],"append":true}]}"#,
    );
    assert!(changed);
    assert_eq!(
        keys,
        w(r#"["sk-judge-test-2","https://judge-2.example/v1/systemone sk-judge-test-3"]"#)
    );

    let (keys, _) = keys_after(
        r#"{"endpoints":[{"base_url":"https://judge.example","from_base_url":"https://judge.example","api_keys":["sk-judge-test-4"],"append":true}]}"#,
    );
    assert_eq!(keys, w(&format!(r#"["{KEY}","sk-judge-test-4"]"#)));
}
