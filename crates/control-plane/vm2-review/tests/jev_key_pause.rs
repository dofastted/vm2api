//! vm2api#4791: a 429 cools a judge key down for a while (Node 2.0.205 `pauseJevKey`), it does not
//! retire it for the life of the process; a 401 pause ends on a panel resume.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use vm2_jscompat::json;
use vm2_jscompat::string::w;
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, MsClock};
use vm2_review::jev::config::JevConfig;
use vm2_review::jev::health::JudgeTarget;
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
}

impl JudgeTransport for Judge {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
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
            })
        })
    }
}

const KEY: &str = "sk-judge-test-1";

fn setup(first: u16) -> (JevClient, Arc<Judge>, Arc<ManualClock>, json::Value) {
    let judge = Arc::new(Judge {
        first,
        calls: AtomicUsize::new(0),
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
