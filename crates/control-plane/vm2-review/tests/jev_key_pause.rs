//! vm2api#4791: a 429 cools a judge key down for a while (Node 2.0.205 `pauseJevKey`), it does not
//! retire it for the life of the process; a 401 pause ends on a panel resume, not on a response
//! that was already in flight.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use vm2_jscompat::json;
use vm2_jscompat::string::{lossy, w};
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, MsClock};
use vm2_review::jev::config::{JevConfig, PatchOutcome, apply_jev_patch, read_jev_config};
use vm2_review::jev::health::{ErrorClass, JudgeTarget};
use vm2_review::jev::http::{JudgeFuture, JudgeReply, JudgeRequest, JudgeTransport};
use vm2_review::jev::usage::NoUsageSink;

struct ManualClock(AtomicI64);

impl MsClock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Answers `first` once, then a passing decision for every asked question.
struct Judge {
    first: u16,
    calls: AtomicUsize,
    last_target: parking_lot::Mutex<(String, String)>,
}

impl JudgeTransport for Judge {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        *self.last_target.lock() = (req.url, req.api_key);
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let first = self.first;
        Box::pin(async move {
            if n == 0 {
                return Ok(JudgeReply::Status {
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
                request_id: None,
            })
        })
    }
}

const KEY: &str = "sk-judge-test-1";

fn setup(first: u16) -> (JevClient, Arc<Judge>, Arc<ManualClock>, json::Value) {
    let judge = Arc::new(Judge {
        first,
        calls: AtomicUsize::new(0),
        last_target: parking_lot::Mutex::default(),
    });
    let clock = Arc::new(ManualClock(AtomicI64::new(1_700_000_000_000)));
    let client = JevClient::new(
        Arc::new(JevBuiltins::fallback_graceful()),
        judge.clone(),
        Arc::new(NoUsageSink),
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

#[tokio::test]
async fn a_429_cools_the_key_down_then_it_is_used_again() {
    let (client, judge, clock, cfg) = setup(429);
    let first = client.classify_raw(&w("hello one"), Some(&cfg), None).await;
    assert_eq!(first.reason(), Some(w("unavailable").as_slice()));
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);

    // Cooling down: the key is skipped.
    let cooling = client.classify_raw(&w("hello two"), Some(&cfg), None).await;
    assert_eq!(cooling.detail(), Some(w("上游限流，冷却中").as_slice()));
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);

    // After the first cooldown (30 s) the key reviews again.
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

    // Reviews that were in flight when the 401 came answer afterwards: a 200 and a 429 must not
    // lift the pause or turn it into a timed cooldown.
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

    // `model-settings.tsx` sends one row per address; "clear saved" replaces its keys (and the
    // save re-arms the new targets).
    let (keys, changed) = keys_after(
        r#"{"base_url":"https://judge.example","endpoints":[{"base_url":"https://judge.example","from_base_url":"https://judge.example","api_keys":["sk-judge-test-2"],"append":false},{"base_url":"https://judge-2.example","api_keys":["sk-judge-test-3"],"append":true}]}"#,
    );
    assert!(changed);
    assert_eq!(
        keys,
        w(r#"["sk-judge-test-2","https://judge-2.example/v1/systemone sk-judge-test-3"]"#)
    );

    // A typed key is added to the saved one unless "clear saved" is ticked.
    let (keys, _) = keys_after(
        r#"{"endpoints":[{"base_url":"https://judge.example","from_base_url":"https://judge.example","api_keys":["sk-judge-test-4"],"append":true}]}"#,
    );
    assert_eq!(keys, w(&format!(r#"["{KEY}","sk-judge-test-4"]"#)));
}
