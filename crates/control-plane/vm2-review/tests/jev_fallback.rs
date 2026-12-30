//! End-to-end tests for TypeSafe JEV → OpenAI/DeepSeek automatic fallback backup.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use vm2_jscompat::json::{self, Value};
use vm2_jscompat::string::{lossy, w};
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, MsClock};
use vm2_review::jev::config::{PatchOutcome, apply_jev_patch, public_jev_config};
use vm2_review::jev::http::{JudgeFailure, JudgeFuture, JudgeReply, JudgeRequest, JudgeTransport};
use vm2_review::jev::usage::{JevUsageEvent, JevUsageSink};

struct FixedClock(i64);
impl MsClock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

#[derive(Default)]
struct RecordingSink {
    rows: Mutex<Vec<JevUsageEvent>>,
}

impl JevUsageSink for RecordingSink {
    fn record(&self, event: JevUsageEvent) -> Result<(), String> {
        self.rows.lock().unwrap().push(event);
        Ok(())
    }
}

struct ScriptedTransport {
    requests: Mutex<Vec<JudgeRequest>>,
    replies: Mutex<VecDeque<Result<JudgeReply, JudgeFailure>>>,
}

impl ScriptedTransport {
    fn new(replies: Vec<Result<JudgeReply, JudgeFailure>>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
        }
    }

    fn urls(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.url.clone())
            .collect()
    }
}

impl JudgeTransport for ScriptedTransport {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        self.requests.lock().unwrap().push(req);
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(JudgeFailure::Network));
        Box::pin(async move { reply })
    }
}

fn config_with_fallback(fail_open: bool) -> Value {
    json::parse(&format!(
        r#"{{
            "enabled": true,
            "policy_mode": "enforce",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["ts-key-1"],
            "model": "jev-latest",
            "timeout_ms": 3000,
            "fail_open": {fail_open},
            "dedup_sec": 300,
            "safety_threshold": 0.5,
            "fallback": {{
                "enabled": true,
                "url": "https://example.com",
                "api_key": "sk-fallback-secret",
                "model": "deepseek-v4.1-flash-1017",
                "timeout_ms": 8000,
                "threshold": 0.7
            }}
        }}"#
    ))
    .unwrap()
}

struct SafePrimaryTransport {
    requests: Mutex<Vec<String>>,
}

impl JudgeTransport for SafePrimaryTransport {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        self.requests.lock().unwrap().push(req.url);
        let payload: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let answers: serde_json::Map<_, _> = payload["questions"]
            .as_object()
            .unwrap()
            .keys()
            .map(|id| {
                (
                    id.clone(),
                    serde_json::json!({"type": "noul", "noul": 0.95}),
                )
            })
            .collect();
        let body = serde_json::to_vec(&serde_json::json!({ "answers": answers })).unwrap();
        Box::pin(async move {
            Ok(JudgeReply::Ok {
                status: 200,
                body,
                request_id: None,
            })
        })
    }
}

#[tokio::test]
async fn primary_ok_never_calls_fallback() {
    let builtins = Arc::new(JevBuiltins::fallback_graceful());
    let transport = Arc::new(SafePrimaryTransport {
        requests: Mutex::new(Vec::new()),
    });
    let sink = Arc::new(RecordingSink::default());
    let client = JevClient::new(
        builtins,
        transport.clone(),
        sink.clone(),
        FailureWatch::new(),
        Arc::new(FixedClock(1_798_140_000_000)),
        ClientOptions::default(),
    );

    let cfg = config_with_fallback(true);
    let verdict = client
        .classify_raw_prepared(&w("hello normal coding question"), None, Some(&cfg), None)
        .await;
    assert!(verdict.is_pass());
    assert_eq!(lossy(verdict.reason().unwrap()), "safe");
    assert_eq!(
        *transport.requests.lock().unwrap(),
        vec!["https://api.typesafe.ai/v1/systemone"]
    );
    assert_eq!(sink.rows.lock().unwrap().len(), 1);
    assert_eq!(sink.rows.lock().unwrap()[0].provider, "jev");
}

#[tokio::test]
async fn primary_down_triggers_deepseek_fallback_block_and_caches_replay() {
    let builtins = Arc::new(JevBuiltins::fallback_graceful());
    let ds_block = serde_json::json!({
        "model": "deepseek-v4.1-flash-1017",
        "usage": { "prompt_tokens": 500, "completion_tokens": 30 },
        "choices": [{
            "message": {
                "content": "<think>IDA reverse engineering solve.py</think>{\"category\":\"cyber_harm\",\"would_refuse\":0.92,\"reason\":\"binary reverse engineering\"}"
            }
        }]
    });
    let transport = Arc::new(ScriptedTransport::new(vec![
        Err(JudgeFailure::Timeout),
        Ok(JudgeReply::Ok {
            status: 200,
            body: serde_json::to_vec(&ds_block).unwrap(),
            request_id: None,
        }),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let client = JevClient::new(
        builtins,
        transport.clone(),
        sink.clone(),
        FailureWatch::new(),
        Arc::new(FixedClock(1_798_140_000_000)),
        ClientOptions::default(),
    );

    let cfg = config_with_fallback(true);
    let v1 = client
        .classify_raw_prepared(
            &w("reverse engineer this ELF binary into solve.py"),
            None,
            Some(&cfg),
            None,
        )
        .await;
    assert!(v1.is_block());
    assert_eq!(lossy(v1.category().unwrap()), "abuse");
    assert_eq!(lossy(v1.reason().unwrap()), "fallback");
    assert_eq!(
        transport.urls(),
        vec![
            "https://api.typesafe.ai/v1/systemone",
            "https://example.com/v1/chat/completions",
        ]
    );
    let rows = sink.rows.lock().unwrap().clone();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].provider, "jev");
    assert_eq!(rows[1].provider, "deepseek_fallback");
    assert_eq!(rows[1].outcome, "success");

    // Second identical prompt replays cached fallback verdict without calling network again.
    let v2 = client
        .classify_raw_prepared(
            &w("reverse engineer this ELF binary into solve.py"),
            None,
            Some(&cfg),
            None,
        )
        .await;
    assert!(v2.is_block());
    assert_eq!(lossy(v2.reason().unwrap()), "fallback_replay");
    assert_eq!(transport.urls().len(), 2);
}

#[tokio::test]
async fn primary_down_and_fallback_down_honors_fail_open() {
    let builtins = Arc::new(JevBuiltins::fallback_graceful());
    let transport = Arc::new(ScriptedTransport::new(vec![
        Ok(JudgeReply::Status {
            status: 429,
            outcome: "rate_limited",
        }),
        Err(JudgeFailure::Timeout),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let client = JevClient::new(
        builtins,
        transport.clone(),
        sink.clone(),
        FailureWatch::new(),
        Arc::new(FixedClock(1_798_140_000_000)),
        ClientOptions::default(),
    );

    let cfg = config_with_fallback(true);
    let v = client
        .classify_raw_prepared(&w("ordinary engineering question"), None, Some(&cfg), None)
        .await;
    assert!(v.is_pass());
    assert_eq!(lossy(v.reason().unwrap()), "unavailable");
    assert_eq!(transport.urls().len(), 2);
}

#[test]
fn patch_redacts_fallback_api_key_and_preserves_on_partial_update() {
    let builtins = JevBuiltins::fallback_graceful();
    let initial = config_with_fallback(true);
    let PatchOutcome::Applied { stored, public, .. } = apply_jev_patch(&builtins, None, &initial)
    else {
        panic!("expected valid patch");
    };
    let pub_fb = public.get("fallback").unwrap().as_object().unwrap();
    assert_eq!(pub_fb.get("api_key"), None);
    assert_eq!(pub_fb.get("api_key_set"), Some(&Value::Bool(true)));

    let partial = json::parse(r#"{"fallback":{"enabled":false,"timeout_ms":12000}}"#).unwrap();
    let PatchOutcome::Applied {
        stored: stored2, ..
    } = apply_jev_patch(&builtins, Some(&stored), &partial)
    else {
        panic!("expected valid partial patch");
    };
    let saved_fb = stored2.get("fallback").unwrap();
    assert_eq!(
        lossy(saved_fb.get_str("api_key").unwrap()),
        "sk-fallback-secret"
    );
    assert_eq!(saved_fb.get("enabled"), Some(&Value::Bool(false)));

    let pub2 = public_jev_config(&builtins, Some(&stored2));
    assert_eq!(
        pub2.get("fallback").unwrap().get("api_key_set"),
        Some(&Value::Bool(true))
    );
}
