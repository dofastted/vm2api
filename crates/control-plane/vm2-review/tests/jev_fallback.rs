//! End-to-end tests for TypeSafe JEV → OpenAI/DeepSeek automatic fallback backup.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vm2_jscompat::json::{self, Value};
use vm2_jscompat::string::{lossy, w};
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, MsClock};
use vm2_review::jev::config::{JevConfig, PatchOutcome, apply_jev_patch, public_jev_config};
use vm2_review::jev::http::{JudgeFailure, JudgeFuture, JudgeReply, JudgeRequest, JudgeTransport};
use vm2_review::jev::usage::{JevUsageEvent, JevUsageSink, jev_key_fingerprint};
use vm2_review::jev::verdict::Verdict;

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
    assert_eq!(client.fallback_cursor(), 0);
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

// ------------------------------------------------------------------------------ several keys

const KEY_A: &str = "sk-backup-aaaa";
const KEY_B: &str = "sk-backup-bbbb";
const KEY_C: &str = "sk-backup-cccc";

fn to_text(v: &Value) -> String {
    lossy(&json::stringify(v))
}

fn fp(key: &str) -> String {
    jev_key_fingerprint(&w(key))
}

/// [`config_with_fallback`] with `keys` (a JSON object: `api_key` / `api_keys` / `timeout_ms`)
/// merged into `fallback`.
fn config_with_keys(keys: &str) -> Value {
    let mut cfg: serde_json::Value =
        serde_json::from_str(&to_text(&config_with_fallback(true))).unwrap();
    let fallback = cfg["fallback"].as_object_mut().unwrap();
    fallback.remove("api_key");
    fallback.extend(serde_json::from_str::<serde_json::Map<_, _>>(keys).unwrap());
    json::parse(&cfg.to_string()).unwrap()
}

fn status(status: u16) -> Result<JudgeReply, JudgeFailure> {
    Ok(JudgeReply::Status {
        status,
        outcome: "http_error",
    })
}

fn benign() -> Result<JudgeReply, JudgeFailure> {
    let body = serde_json::json!({
        "choices": [{ "message": { "content": "{\"category\":\"benign\",\"would_refuse\":0.05}" } }]
    });
    Ok(JudgeReply::Ok {
        status: 200,
        body: serde_json::to_vec(&body).unwrap(),
        request_id: None,
    })
}

/// The primary always times out; the backup answers from the script, each reply after `delay`.
struct BackupTransport {
    replies: Mutex<VecDeque<Result<JudgeReply, JudgeFailure>>>,
    delay: Duration,
    backup: Mutex<Vec<JudgeRequest>>,
}

impl BackupTransport {
    fn keys(&self) -> Vec<String> {
        let sent = self.backup.lock().unwrap();
        sent.iter().map(|r| r.api_key.clone()).collect()
    }
}

impl JudgeTransport for BackupTransport {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        if req.url.contains("typesafe.ai") {
            return Box::pin(async { Err(JudgeFailure::Timeout) });
        }
        let deadline = req.deadline;
        self.backup.lock().unwrap().push(req);
        let reply = self.replies.lock().unwrap().pop_front();
        Box::pin(async move {
            tokio::time::timeout_at(deadline, tokio::time::sleep(self.delay))
                .await
                .map_err(|_| JudgeFailure::Timeout)?;
            reply.expect("unexpected backup call")
        })
    }
}

struct Rig {
    client: JevClient,
    transport: Arc<BackupTransport>,
    sink: Arc<RecordingSink>,
}

impl Rig {
    fn new(delay_ms: u64, replies: Vec<Result<JudgeReply, JudgeFailure>>) -> Self {
        let transport = Arc::new(BackupTransport {
            replies: Mutex::new(replies.into()),
            delay: Duration::from_millis(delay_ms),
            backup: Mutex::new(Vec::new()),
        });
        let sink = Arc::new(RecordingSink::default());
        let client = JevClient::new(
            Arc::new(JevBuiltins::fallback_graceful()),
            transport.clone(),
            sink.clone(),
            FailureWatch::new(),
            Arc::new(FixedClock(1_798_140_000_000)),
            ClientOptions::default(),
        );
        Self {
            client,
            transport,
            sink,
        }
    }

    async fn ask(&self, text: &str, cfg: &Value) -> Verdict {
        self.client
            .classify_raw_prepared(&w(text), None, Some(cfg), None)
            .await
    }

    /// `(key fingerprint, http status, outcome)` of the backup rows.
    fn backup_rows(&self) -> Vec<(String, Option<i32>, String)> {
        let rows = self.sink.rows.lock().unwrap();
        rows.iter()
            .filter(|r| r.provider == "deepseek_fallback")
            .map(|r| (r.key_fingerprint.clone(), r.http_status, r.outcome.clone()))
            .collect()
    }
}

#[tokio::test]
async fn legacy_single_key_is_tried_once_even_on_429() {
    let rig = Rig::new(0, vec![benign(), status(429)]);
    let cfg = config_with_keys(&format!(r#"{{"api_key":"{KEY_A}"}}"#));
    let ok = rig.ask("question one", &cfg).await;
    assert_eq!(lossy(ok.reason().unwrap()), "fallback_safe");
    let limited = rig.ask("question two", &cfg).await;
    assert_eq!(lossy(limited.reason().unwrap()), "unavailable");
    assert_eq!(rig.transport.keys(), vec![KEY_A, KEY_A]);
}

#[tokio::test]
async fn keyless_relay_still_gets_one_call() {
    let rig = Rig::new(0, vec![benign()]);
    let verdict = rig.ask("question", &config_with_keys("{}")).await;
    assert_eq!(lossy(verdict.reason().unwrap()), "fallback_safe");
    assert_eq!(rig.transport.keys(), vec![""]);
}

#[tokio::test]
async fn keys_are_merged_and_rotated_and_replays_do_not_move_the_cursor() {
    let rig = Rig::new(0, vec![benign(), benign(), benign(), benign()]);
    let cfg = config_with_keys(&format!(
        r#"{{"api_key":"{KEY_A}","api_keys":[" {KEY_B} ","","{KEY_A}","{KEY_C}","{KEY_B}"]}}"#
    ));
    for i in 0..4 {
        rig.ask(&format!("question {i}"), &cfg).await;
    }
    assert_eq!(rig.transport.keys(), vec![KEY_A, KEY_B, KEY_C, KEY_A]);
    let replay = rig.ask("question 0", &cfg).await;
    assert_eq!(lossy(replay.reason().unwrap()), "fallback_replay");
    assert_eq!(rig.client.fallback_cursor(), 4);
}

#[tokio::test]
async fn exhausted_key_hands_over_to_the_next_one() {
    for code in [401, 402, 429] {
        let rig = Rig::new(0, vec![status(code), benign()]);
        let cfg = config_with_keys(&format!(r#"{{"api_keys":["{KEY_A}","{KEY_B}"]}}"#));
        let verdict = rig.ask("question", &cfg).await;
        assert_eq!(lossy(verdict.reason().unwrap()), "fallback_safe", "{code}");
        assert_eq!(rig.transport.keys(), vec![KEY_A, KEY_B]);
        assert_eq!(
            rig.backup_rows(),
            vec![
                (fp(KEY_A), Some(i32::from(code)), "http_error".to_owned()),
                (fp(KEY_B), Some(200), "success".to_owned()),
            ]
        );
    }
}

#[tokio::test]
async fn other_failures_do_not_try_another_key() {
    let failures = [
        status(500),
        status(503),
        status(403),
        Err(JudgeFailure::Timeout),
        Err(JudgeFailure::Network),
        Ok(JudgeReply::Ok {
            status: 200,
            body: b"not json".to_vec(),
            request_id: None,
        }),
    ];
    for failure in failures {
        let rig = Rig::new(0, vec![failure]);
        let cfg = config_with_keys(&format!(r#"{{"api_keys":["{KEY_A}","{KEY_B}"]}}"#));
        let verdict = rig.ask("question", &cfg).await;
        assert_eq!(lossy(verdict.reason().unwrap()), "unavailable");
        assert_eq!(rig.transport.keys(), vec![KEY_A]);
    }
}

#[tokio::test]
async fn all_keys_failing_is_one_round_then_fail_open_without_leaking_keys() {
    let rig = Rig::new(0, vec![status(429), status(401), status(402)]);
    let cfg = config_with_keys(&format!(
        r#"{{"api_key":"{KEY_A}","api_keys":["{KEY_B}","{KEY_C}"]}}"#
    ));
    let verdict = rig.ask("question", &cfg).await;
    assert!(verdict.is_pass());
    assert_eq!(lossy(verdict.reason().unwrap()), "unavailable");
    assert_eq!(rig.transport.keys(), vec![KEY_A, KEY_B, KEY_C]);
    let fingerprints: Vec<String> = rig.backup_rows().into_iter().map(|r| r.0).collect();
    assert_eq!(fingerprints, vec![fp(KEY_A), fp(KEY_B), fp(KEY_C)]);

    let typed = JevConfig::from_raw(rig.client.builtins(), Some(&cfg));
    let seen = format!(
        "{verdict:?} {:?} {:?} {:?}",
        rig.sink.rows.lock().unwrap(),
        rig.transport.backup.lock().unwrap(),
        typed.fallback
    );
    assert!(!seen.contains("sk-backup"), "{seen}");
    // `JsString` prints as numbers: check that form too.
    let units = format!("{:?}", w(KEY_A));
    assert!(!seen.contains(units.trim_matches(['[', ']'])));
}

#[tokio::test]
async fn all_attempts_share_one_timeout_budget() {
    let rig = Rig::new(400, vec![status(429), status(429), status(429)]);
    let cfg = config_with_keys(&format!(
        r#"{{"api_keys":["{KEY_A}","{KEY_B}","{KEY_C}"],"timeout_ms":600}}"#
    ));
    let started = tokio::time::Instant::now();
    let verdict = rig.ask("question", &cfg).await;
    assert_eq!(lossy(verdict.reason().unwrap()), "unavailable");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(1000), "{elapsed:?}");
    // The second call runs out of the shared budget; the third key is never tried.
    assert_eq!(rig.transport.keys(), vec![KEY_A, KEY_B]);
    assert_eq!(rig.backup_rows()[1].2, "network_error");
}

fn applied(current: Option<&Value>, body: &str) -> (Value, Value) {
    let builtins = JevBuiltins::fallback_graceful();
    match apply_jev_patch(&builtins, current, &json::parse(body).unwrap()) {
        PatchOutcome::Applied { stored, public, .. } => (stored, public),
        PatchOutcome::Invalid(p) => panic!("{:?}", p.iter().map(|x| lossy(x)).collect::<Vec<_>>()),
    }
}

fn stored_keys(stored: &Value) -> Vec<String> {
    let cfg = JevConfig::from_raw(&JevBuiltins::fallback_graceful(), Some(stored));
    let pool = cfg.fallback.unwrap().key_pool();
    pool.iter().map(|k| lossy(k)).collect()
}

#[test]
fn saving_never_echoes_or_drops_the_key_list() {
    let body = to_text(&config_with_keys(&format!(
        r#"{{"api_key":"{KEY_A}","api_keys":["{KEY_B}","{KEY_C}"]}}"#
    )));
    let (saved, public) = applied(None, &body);
    let echoed = to_text(&public);
    assert!(!echoed.contains("sk-backup"), "{echoed}");
    let public_fallback = public.get("fallback").unwrap();
    assert_eq!(public_fallback.get("api_keys"), None);
    assert_eq!(
        public_fallback.get("api_key_count"),
        Some(&Value::Number(3.0))
    );

    let all = vec![KEY_A, KEY_B, KEY_C];
    // Unrelated edits, blank inputs and the public object sent back all keep the saved keys.
    let round_trip = format!(r#"{{"fallback":{}}}"#, to_text(public_fallback));
    for keep in [
        r#"{"timeout_ms":5000}"#,
        r#"{"fallback":{"enabled":false}}"#,
        r#"{"fallback":{"api_key":"","api_keys":[]}}"#,
        r#"{"fallback":{"api_keys":["","  "]}}"#,
        round_trip.as_str(),
    ] {
        let (next, _) = applied(Some(&saved), keep);
        assert_eq!(stored_keys(&next), all, "{keep}");
    }

    // Each field is replaced or cleared on its own.
    let (next, _) = applied(Some(&saved), r#"{"fallback":{"api_key":"sk-new"}}"#);
    assert_eq!(stored_keys(&next), vec!["sk-new", KEY_B, KEY_C]);
    let (next, _) = applied(Some(&saved), r#"{"fallback":{"api_keys":["sk-new"]}}"#);
    assert_eq!(stored_keys(&next), vec![KEY_A, "sk-new"]);
    let (next, _) = applied(Some(&saved), r#"{"fallback":{"api_keys":null}}"#);
    assert_eq!(stored_keys(&next), vec![KEY_A]);
    let (next, _) = applied(Some(&saved), r#"{"fallback":{"api_key":null}}"#);
    assert_eq!(stored_keys(&next), vec![KEY_B, KEY_C]);
}

#[test]
fn single_key_settings_are_stored_as_before() {
    let body = to_text(&config_with_fallback(true));
    let (saved, _) = applied(None, &body);
    assert_eq!(saved.get("fallback").unwrap().get("api_keys"), None);
    assert_eq!(stored_keys(&saved), vec!["sk-fallback-secret"]);
}

#[test]
fn invalid_key_lists_are_rejected_without_echoing_them() {
    let builtins = JevBuiltins::fallback_graceful();
    let many = vec![format!("\"{KEY_A}\""); 33].join(",");
    for bad in [
        format!(r#""{KEY_A}""#),
        format!(r#"["{KEY_A}",7]"#),
        format!("[{many}]"),
    ] {
        let body = json::parse(&format!(r#"{{"fallback":{{"api_keys":{bad}}}}}"#)).unwrap();
        let PatchOutcome::Invalid(problems) = apply_jev_patch(&builtins, None, &body) else {
            panic!("expected a rejected patch: {bad}");
        };
        assert_eq!(problems.len(), 1);
        assert!(!lossy(&problems[0]).contains("sk-backup"));
    }
}

// ------------------------------------------------------------- every primary key out of service

struct ManualClock(AtomicI64);
impl MsClock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// A client over a scripted transport on a clock the test moves.
fn scripted(
    replies: Vec<Result<JudgeReply, JudgeFailure>>,
) -> (JevClient, Arc<ScriptedTransport>, Arc<ManualClock>) {
    let transport = Arc::new(ScriptedTransport::new(replies));
    let clock = Arc::new(ManualClock(AtomicI64::new(1_798_140_000_000)));
    let client = JevClient::new(
        Arc::new(JevBuiltins::fallback_graceful()),
        transport.clone(),
        Arc::new(RecordingSink::default()),
        FailureWatch::new(),
        clock.clone(),
        ClientOptions::default(),
    );
    (client, transport, clock)
}

const PRIMARY: &str = "https://api.typesafe.ai/v1/systemone";
const BACKUP: &str = "https://example.com/v1/chat/completions";

async fn ask(client: &JevClient, text: &str, cfg: &Value) -> Verdict {
    client
        .classify_raw_prepared(&w(text), None, Some(cfg), None)
        .await
}

#[tokio::test]
async fn paused_primary_keys_go_straight_to_the_backup_until_they_recover() {
    let cfg = config_with_fallback(true);
    let (client, transport, clock) =
        scripted(vec![status(429), benign(), benign(), status(500), benign()]);

    assert_eq!(
        lossy(ask(&client, "one", &cfg).await.reason().unwrap()),
        "fallback_safe"
    );
    assert_eq!(transport.urls(), [PRIMARY, BACKUP]);

    // The only key is cooling down now: the backup is asked without touching the primary.
    assert_eq!(
        lossy(ask(&client, "two", &cfg).await.reason().unwrap()),
        "fallback_safe"
    );
    assert_eq!(transport.urls(), [PRIMARY, BACKUP, BACKUP]);

    // The backup's verdict is cached as usual.
    let again = ask(&client, "two", &cfg).await;
    assert_eq!(lossy(again.reason().unwrap()), "fallback_replay");
    assert_eq!(transport.urls().len(), 3);

    // Once the cooldown is over the primary is asked first again.
    clock.0.fetch_add(3_600_000, Ordering::SeqCst);
    ask(&client, "three", &cfg).await;
    assert_eq!(transport.urls()[3..], [PRIMARY, BACKUP]);
}

#[tokio::test]
async fn a_key_paused_for_good_still_leaves_the_backup() {
    let cfg = config_with_fallback(false);
    let (client, transport, clock) = scripted(vec![status(401), benign(), benign()]);
    ask(&client, "one", &cfg).await;
    clock.0.fetch_add(86_400_000, Ordering::SeqCst);
    assert!(ask(&client, "two", &cfg).await.is_pass());
    assert_eq!(transport.urls(), [PRIMARY, BACKUP, BACKUP]);
}

#[tokio::test]
async fn paused_primary_and_failing_backup_follow_fail_open() {
    for fail_open in [true, false] {
        let cfg = config_with_fallback(fail_open);
        let (client, transport, _clock) = scripted(vec![status(429), status(500), status(500)]);
        ask(&client, "one", &cfg).await;
        let v = ask(&client, "two", &cfg).await;
        assert_eq!(v.is_pass(), fail_open);
        assert_eq!(transport.urls(), [PRIMARY, BACKUP, BACKUP]);
    }
}

#[tokio::test]
async fn paused_primary_without_an_active_backup_makes_no_call() {
    let mut cfg: serde_json::Value =
        serde_json::from_str(&to_text(&config_with_fallback(true))).unwrap();
    cfg["fallback"]["enabled"] = false.into();
    let cfg = json::parse(&cfg.to_string()).unwrap();
    let (client, transport, _clock) = scripted(vec![status(429)]);
    ask(&client, "one", &cfg).await;
    let v = ask(&client, "two", &cfg).await;
    assert_eq!(lossy(v.reason().unwrap()), "unavailable");
    assert_eq!(transport.urls(), [PRIMARY]);
}
