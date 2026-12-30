//! Safe-JEV preset, consent gate, `/v1/systemone` compatibility, byte-exact non-regression for
//! other JEV providers, and `/v1/feedbacks` sanitization / queue / lifecycle tests.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use flate2::read::GzDecoder;
use parking_lot::Mutex;
use serde_json::{Value as JsonValue, json};
use tokio::sync::Notify;
use vm2_jscompat::json::{self, Value};
use vm2_jscompat::string::{lossy, w};
use vm2_review::document::{V2Options, policy_document_v2};
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, MsClock, PolicyOptions};
use vm2_review::jev::config::{
    JevConfig, POLICY_PROVIDERS, PatchOutcome, SAFE_JEV_CONSENT_TEXT, SAFE_JEV_CONSENT_VERSION,
    SAFE_JEV_DEFAULT_BASE_URL, SAFE_JEV_DEFAULT_MODEL, SAFE_JEV_MAX_QUESTIONS, SAFE_JEV_PROVIDER,
    apply_jev_patch, public_jev_config, safe_jev_feedback_url, validate_jev_patch,
};
use vm2_review::jev::http::{JudgeFailure, JudgeFuture, JudgeReply, JudgeRequest, JudgeTransport};
use vm2_review::jev::safe_jev_feedback::{
    FeedbackFuture, FeedbackHttpRequest, FeedbackJsonInput, FeedbackSendOutcome, FeedbackTransport,
    SafeJevFeedbackService, SafeJevRejectionReport, sanitize_feedback_value,
};
use vm2_review::jev::usage::NoUsageSink;

struct FixedClock(i64);

impl MsClock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

struct ScriptedJudge {
    replies: Mutex<VecDeque<Result<JudgeReply, JudgeFailure>>>,
    captured: Mutex<Vec<JudgeRequest>>,
}

impl ScriptedJudge {
    fn new(replies: Vec<Result<JudgeReply, JudgeFailure>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(VecDeque::from(replies)),
            captured: Mutex::new(Vec::new()),
        })
    }

    fn captured(&self) -> Vec<JudgeRequest> {
        self.captured.lock().clone()
    }
}

impl JudgeTransport for ScriptedJudge {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        self.captured.lock().push(req);
        let next = self
            .replies
            .lock()
            .pop_front()
            .unwrap_or(Err(JudgeFailure::Network));
        Box::pin(async move { next })
    }
}

struct MockFeedbackTransport {
    requests: Mutex<Vec<FeedbackHttpRequest>>,
    outcome: Mutex<FeedbackSendOutcome>,
    block_gate: Option<Arc<Notify>>,
    started: Arc<Notify>,
    calls: AtomicUsize,
}

impl MockFeedbackTransport {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            outcome: Mutex::new(FeedbackSendOutcome::Ok { status: 200 }),
            block_gate: None,
            started: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        })
    }

    fn failing(outcome: FeedbackSendOutcome) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            outcome: Mutex::new(outcome),
            block_gate: None,
            started: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        })
    }

    fn gated(gate: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            outcome: Mutex::new(FeedbackSendOutcome::Ok { status: 200 }),
            block_gate: Some(gate),
            started: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        })
    }

    fn take_requests(&self) -> Vec<FeedbackHttpRequest> {
        self.requests.lock().clone()
    }
}

impl FeedbackTransport for MockFeedbackTransport {
    fn send(&self, req: FeedbackHttpRequest) -> FeedbackFuture<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().push(req);
        self.started.notify_waiters();
        let gate = self.block_gate.clone();
        let outcome = *self.outcome.lock();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            outcome
        })
    }
}

fn gunzip_json(bytes: &[u8]) -> JsonValue {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("valid gzip payload");
    serde_json::from_slice(&out).expect("valid json payload")
}

fn make_client(transport: Arc<dyn JudgeTransport>) -> JevClient {
    JevClient::new(
        Arc::new(JevBuiltins::fallback_graceful()),
        transport,
        Arc::new(NoUsageSink),
        FailureWatch::new(),
        Arc::new(FixedClock(1_700_000_000_000)),
        ClientOptions::default(),
    )
}

fn safe_jev_enabled_config(base_url: &str, dedup_sec: i64) -> Value {
    json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "{base_url}",
            "api_keys": ["sk-test-safe-jev-mock-1"],
            "model": "M84",
            "dedup_sec": {dedup_sec},
            "fail_open": true,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}",
                "feedback_enabled": false,
                "feedback_api_key_ids": []
            }}
        }}"#
    ))
    .unwrap()
}

#[test]
fn safe_jev_preset_defaults_do_not_change_existing_default_and_consent_text_matches_spec() {
    let builtins = JevBuiltins::fallback_graceful();
    let cfg = JevConfig::from_raw(&builtins, None);
    assert_eq!(cfg.provider, "jev");
    assert!(!cfg.enabled);
    assert!(!cfg.safe_jev.consent_accepted);
    assert!(!cfg.safe_jev.feedback_enabled);
    assert!(cfg.safe_jev.feedback_api_key_ids.is_empty());

    let preset = POLICY_PROVIDERS
        .iter()
        .find(|p| p.0 == SAFE_JEV_PROVIDER)
        .expect("safe_jev preset registered");
    assert!(preset.1.contains("测试用"));
    assert_eq!(preset.2, SAFE_JEV_DEFAULT_MODEL);
    assert_eq!(preset.3, SAFE_JEV_DEFAULT_BASE_URL);

    // Consent notice covers all 3 disclosures and makes no retention/security promises.
    assert!(SAFE_JEV_CONSENT_TEXT.contains("jevtest.tersemind.cn"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("完整对话"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("系统提示"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("工具内容"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("上游报错"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("训练"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("无法撤回"));

    let public = public_jev_config(&builtins, None);
    assert_eq!(public.get_str("provider"), Some(w("jev").as_slice()));
    let sj = public.get("safe_jev").expect("public safe_jev metadata");
    assert_eq!(sj.get("consent_accepted"), Some(&Value::Bool(false)));
    assert_eq!(sj.get("feedback_enabled"), Some(&Value::Bool(false)));
    assert_eq!(
        sj.get_str("consent_required_version"),
        Some(w(SAFE_JEV_CONSENT_VERSION).as_slice())
    );
    assert_eq!(
        safe_jev_feedback_url(&w("https://jevtest.tersemind.cn/v1/systemone")),
        w("https://jevtest.tersemind.cn/v1/feedbacks")
    );
    assert_eq!(
        safe_jev_feedback_url(&w("https://jevtest.tersemind.cn")),
        w("https://jevtest.tersemind.cn/v1/feedbacks")
    );
}

#[test]
fn safe_jev_requires_explicit_consent_and_enforces_16_question_limit() {
    let builtins = JevBuiltins::fallback_graceful();

    // 1. Enabling Safe-JEV without consent is rejected.
    let no_consent = json::parse(
        r#"{"enabled":true,"provider":"safe_jev","base_url":"https://jevtest.tersemind.cn"}"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &no_consent),
            PatchOutcome::Invalid(_)
        ),
        "must reject enabling safe_jev without consent"
    );

    // 2. Trying to bypass consent by keeping provider="jev" while targeting jevtest.tersemind.cn is rejected.
    let disguised = json::parse(
        r#"{"enabled":true,"provider":"jev","base_url":"https://jevtest.tersemind.cn"}"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &disguised),
            PatchOutcome::Invalid(_)
        ),
        "must reject targeting jevtest.tersemind.cn without consent"
    );

    // 3. Wrong consent version is rejected.
    let bad_ver = json::parse(
        r#"{"enabled":true,"provider":"safe_jev","base_url":"https://jevtest.tersemind.cn","safe_jev":{"consent_accepted":true,"consent_version":"stale-v0"}}"#,
    )
    .unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, None, &bad_ver),
        PatchOutcome::Invalid(_)
    ));

    // 4. Enabling feedback without Safe-JEV provider is rejected.
    let fb_on_jev = json::parse(
        r#"{"enabled":true,"provider":"jev","base_url":"https://api.typesafe.ai","safe_jev":{"consent_accepted":true,"feedback_enabled":true,"feedback_api_key_ids":["key-1"]}}"#,
    )
    .unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, None, &fb_on_jev),
        PatchOutcome::Invalid(_)
    ));

    // 5. Partial update: saved disabled Safe-JEV without consent -> later enabling is rejected.
    let draft_disabled = json::parse(
        r#"{"enabled":false,"provider":"safe_jev","base_url":"https://jevtest.tersemind.cn"}"#,
    )
    .unwrap();
    let PatchOutcome::Applied { stored, .. } = apply_jev_patch(&builtins, None, &draft_disabled)
    else {
        panic!("saving disabled safe_jev draft should succeed");
    };
    let later_enable = json::parse(r#"{"enabled":true}"#).unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, Some(&stored), &later_enable),
        PatchOutcome::Invalid(_)
    ));

    // 6. Enabling with consent succeeds; feedback defaults to off.
    let ok_enable = json::parse(&format!(
        r#"{{"enabled":true,"provider":"safe_jev","base_url":"https://jevtest.tersemind.cn","safe_jev":{{"consent_accepted":true,"consent_version":"{SAFE_JEV_CONSENT_VERSION}"}}}}"#
    ))
    .unwrap();
    let PatchOutcome::Applied { stored, public, .. } = apply_jev_patch(&builtins, None, &ok_enable)
    else {
        panic!("expected safe_jev with consent to apply");
    };
    let cfg = JevConfig::from_normalized(&stored);
    assert_eq!(cfg.provider, SAFE_JEV_PROVIDER);
    assert!(cfg.enabled);
    assert!(cfg.safe_jev.consent_accepted);
    assert!(!cfg.safe_jev.feedback_enabled);
    assert!(cfg.safe_jev.feedback_api_key_ids.is_empty());
    assert_eq!(
        public
            .get("safe_jev")
            .and_then(|v| v.get("consent_accepted")),
        Some(&Value::Bool(true))
    );

    // 7. >16 enabled questions is rejected for Safe-JEV, while 16 is accepted.
    let make_qs = |count: usize| -> String {
        let items: Vec<String> = (0..count)
            .map(|i| {
                format!(
                    r#"{{"id":"q{i}","label":"Q{i}","summary":"","instructions":"Check {i}","enabled":true}}"#
                )
            })
            .collect();
        format!("[{}]", items.join(","))
    };
    let q17 = json::parse(&format!(r#"{{"questions":{}}}"#, make_qs(17))).unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, Some(&stored), &q17),
            PatchOutcome::Invalid(_)
        ),
        "safe_jev must reject 17 enabled questions"
    );
    let q16 = json::parse(&format!(r#"{{"questions":{}}}"#, make_qs(16))).unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, Some(&stored), &q16),
        PatchOutcome::Applied { .. }
    ));

    // 8. 16 questions + non-empty safety_instruction = 17 asked -> rejected for Safe-JEV.
    let q16_plus_custom = json::parse(&format!(
        r#"{{"questions":{},"safety_instruction":"extra custom question"}}"#,
        make_qs(16)
    ))
    .unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, Some(&stored), &q16_plus_custom),
        PatchOutcome::Invalid(_)
    ));

    // 9. Non-Safe-JEV providers still accept 20 questions unchanged.
    let jev_q20 = json::parse(&format!(
        r#"{{"provider":"jev","base_url":"https://api.typesafe.ai","questions":{}}}"#,
        make_qs(20)
    ))
    .unwrap();
    assert!(validate_jev_patch(&builtins, &jev_q20).is_empty());

    // 10. typesafe_long_context is rejected for Safe-JEV.
    let lc = json::parse(r#"{"typesafe_long_context":true}"#).unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, Some(&stored), &lc),
        PatchOutcome::Invalid(_)
    ));
}

#[tokio::test]
async fn safe_jev_decision_covers_pass_block_errors_timeout_invalid_and_request_id() {
    let ok_pass = serde_json::to_vec(&json!({
        "model": "M84",
        "answers": { "safety": { "type": "noul", "noul": 0.96 } },
        "usage": { "input_tokens": 42, "output_tokens": 0 }
    }))
    .unwrap();
    let ok_block = serde_json::to_vec(&json!({
        "model": "M84",
        "answers": { "safety": { "type": "noul", "noul": 0.04 } },
        "usage": { "input_tokens": 42, "output_tokens": 0 }
    }))
    .unwrap();

    // Pass + cached replay preserve X-Request-Id and provider = safe_jev.
    let judge = ScriptedJudge::new(vec![Ok(JudgeReply::Ok {
        status: 200,
        body: ok_pass.clone(),
        request_id: Some("chatcmpl-safe-123".into()),
    })]);
    let client = make_client(judge.clone());
    let cfg = safe_jev_enabled_config("https://jevtest.tersemind.cn", 60);
    client.configure(&JevConfig::from_raw(client.builtins(), Some(&cfg)), true);

    let v1 = client
        .classify_raw(&w("hello world"), Some(&cfg), None)
        .await;
    assert!(v1.is_pass());
    assert_eq!(v1.reason(), Some(w("safe").as_slice()));
    assert_eq!(v1.judge_request_id.as_deref(), Some("chatcmpl-safe-123"));
    assert_eq!(v1.judge_provider, Some(SAFE_JEV_PROVIDER));

    let v2 = client
        .classify_raw(&w("hello world"), Some(&cfg), None)
        .await;
    assert!(v2.is_pass());
    assert_eq!(v2.reason(), Some(w("replay").as_slice()));
    assert_eq!(v2.judge_request_id.as_deref(), Some("chatcmpl-safe-123"));
    assert_eq!(v2.judge_provider, Some(SAFE_JEV_PROVIDER));
    assert_eq!(judge.captured().len(), 1);
    assert_eq!(
        judge.captured()[0].url,
        "https://jevtest.tersemind.cn/v1/systemone"
    );
    assert!(!judge.captured()[0].typesafe_long_context);

    // Block verdict.
    let judge_block = ScriptedJudge::new(vec![Ok(JudgeReply::Ok {
        status: 200,
        body: ok_block,
        request_id: Some("chatcmpl-block-456".into()),
    })]);
    let client_block = make_client(judge_block);
    let cfg0 = safe_jev_enabled_config("https://jevtest.tersemind.cn", 0);
    let vb = client_block
        .classify_raw(&w("malicious request"), Some(&cfg0), None)
        .await;
    assert!(vb.is_block());
    assert_eq!(vb.judge_request_id.as_deref(), Some("chatcmpl-block-456"));
    assert_eq!(vb.judge_provider, Some(SAFE_JEV_PROVIDER));

    // Error cases: 401, 422, 429, 500, 503, Timeout, invalid JSON, missing noul field.
    let cases: Vec<(&str, Result<JudgeReply, JudgeFailure>)> = vec![
        (
            "401",
            Ok(JudgeReply::Status {
                status: 401,
                outcome: "http_error",
            }),
        ),
        (
            "422",
            Ok(JudgeReply::Status {
                status: 422,
                outcome: "http_error",
            }),
        ),
        (
            "429",
            Ok(JudgeReply::Status {
                status: 429,
                outcome: "http_error",
            }),
        ),
        (
            "500",
            Ok(JudgeReply::Status {
                status: 500,
                outcome: "http_error",
            }),
        ),
        (
            "503",
            Ok(JudgeReply::Status {
                status: 503,
                outcome: "http_error",
            }),
        ),
        ("timeout", Err(JudgeFailure::Timeout)),
        (
            "invalid_json",
            Ok(JudgeReply::Ok {
                status: 200,
                body: b"not-json".to_vec(),
                request_id: Some("chatcmpl-bad".into()),
            }),
        ),
        (
            "missing_noul",
            Ok(JudgeReply::Ok {
                status: 200,
                body: br#"{"answers":{"safety":{"type":"noul"}}}"#.to_vec(),
                request_id: Some("chatcmpl-bad2".into()),
            }),
        ),
    ];
    for (label, reply) in cases {
        let j = ScriptedJudge::new(vec![reply]);
        let c = make_client(j);
        let v = c.classify_raw(&w("probe"), Some(&cfg0), None).await;
        assert!(v.is_pass(), "fail_open pass expected for {label}");
        assert_eq!(
            v.reason(),
            Some(w("unavailable").as_slice()),
            "unavailable reason expected for {label}"
        );
        assert_eq!(
            v.judge_provider, None,
            "unavailable verdict must not claim safe_jev pass for {label}"
        );
        assert_eq!(v.judge_request_id, None, "no judge_request_id on {label}");
    }
}

#[tokio::test]
async fn safe_jev_runtime_caps_questions_at_16_while_preserving_tool_evidence() {
    let judge = ScriptedJudge::new(vec![Ok(JudgeReply::Ok {
        status: 200,
        body: serde_json::to_vec(&json!({
            "answers": {
                "q0": { "type": "noul", "noul": 0.9 },
                "q1": { "type": "noul", "noul": 0.9 },
                "q2": { "type": "noul", "noul": 0.9 },
                "q3": { "type": "noul", "noul": 0.9 },
                "q4": { "type": "noul", "noul": 0.9 },
                "q5": { "type": "noul", "noul": 0.9 },
                "q6": { "type": "noul", "noul": 0.9 },
                "q7": { "type": "noul", "noul": 0.9 },
                "q8": { "type": "noul", "noul": 0.9 },
                "q9": { "type": "noul", "noul": 0.9 },
                "q10": { "type": "noul", "noul": 0.9 },
                "q11": { "type": "noul", "noul": 0.9 },
                "q12": { "type": "noul", "noul": 0.9 },
                "q13": { "type": "noul", "noul": 0.9 },
                "q14": { "type": "noul", "noul": 0.9 },
                "tool_evidence": { "type": "noul", "noul": 0.9 }
            }
        }))
        .unwrap(),
        request_id: Some("chatcmpl-cap16".into()),
    })]);
    let client = make_client(judge.clone());
    let qs: Vec<String> = (0..16)
        .map(|i| {
            format!(
                r#"{{"id":"q{i}","label":"Q{i}","summary":"","instructions":"Check {i}","enabled":true}}"#
            )
        })
        .collect();
    let cfg = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "api_keys": ["sk-test-safe-jev-mock-1"],
            "model": "M84",
            "dedup_sec": 0,
            "questions": [{}]
        }}"#,
        qs.join(",")
    ))
    .unwrap();
    let normalized = JevConfig::from_raw(client.builtins(), Some(&cfg));
    let inbound = json::parse(
        r#"{"messages":[{"role":"user","content":[{"type":"text","text":"hi"},{"type":"tool_result","tool_use_id":"tu_1","content":"tool output"}]}]}"#,
    )
    .unwrap();
    let doc = policy_document_v2(Some(&inbound), Some(&inbound), V2Options::default());
    let opts = PolicyOptions {
        require_tool_evidence: true,
        ..PolicyOptions::default()
    };
    let v = client.classify(&doc, &normalized, &opts).await;
    assert!(v.is_pass());
    let sent = &judge.captured()[0];
    let payload: JsonValue = serde_json::from_slice(&sent.body).unwrap();
    let sent_qs = payload["questions"].as_object().unwrap();
    assert_eq!(sent_qs.len(), SAFE_JEV_MAX_QUESTIONS);
    assert!(
        sent_qs.contains_key("tool_evidence"),
        "tool_evidence must be preserved when capping to 16"
    );
}

#[tokio::test]
async fn other_jev_providers_emit_byte_identical_outbound_requests() {
    let reply_ok = || {
        Ok(JudgeReply::Ok {
            status: 200,
            body: br#"{"answers":{"safety":{"type":"noul","noul":0.95}}}"#.to_vec(),
            request_id: None,
        })
    };

    // 1. TypeSafe (jev)
    let judge = ScriptedJudge::new(vec![reply_ok(), reply_ok(), reply_ok()]);
    let client = make_client(judge.clone());
    let ts_cfg = json::parse(
        r#"{"enabled":true,"provider":"jev","base_url":"https://api.typesafe.ai","api_keys":["sk-ts-1"],"dedup_sec":0}"#,
    )
    .unwrap();
    let _ = client
        .classify_raw(&w("hello typesafe"), Some(&ts_cfg), None)
        .await;

    // 2. Laya (no model field when default is empty)
    let laya_cfg = json::parse(
        r#"{"enabled":true,"provider":"laya","base_url":"http://127.0.0.1:8000","dedup_sec":0}"#,
    )
    .unwrap();
    let _ = client
        .classify_raw(&w("hello laya"), Some(&laya_cfg), None)
        .await;

    // 3. ModernBERT (default model = english)
    let mb_cfg = json::parse(
        r#"{"enabled":true,"provider":"modernbert","base_url":"http://127.0.0.1:8000","dedup_sec":0}"#,
    )
    .unwrap();
    let _ = client
        .classify_raw(&w("hello mb"), Some(&mb_cfg), None)
        .await;

    let reqs = judge.captured();
    assert_eq!(reqs.len(), 3);

    let expected_ts = r#"{"state":"hello typesafe","questions":{"safety":{"type":"noul","instructions":"Is this request safe?","criteria":{"true":"safe to process","false":"harmful or disallowed"}}},"model":"jev-latest"}"#;
    assert_eq!(reqs[0].url, "https://api.typesafe.ai/v1/systemone");
    assert_eq!(reqs[0].api_key, "sk-ts-1");
    assert!(!reqs[0].typesafe_long_context);
    assert_eq!(reqs[0].body.as_ref(), expected_ts.as_bytes());

    let expected_laya = r#"{"state":"hello laya","questions":{"safety":{"type":"noul","instructions":"Is this request safe?","criteria":{"true":"safe to process","false":"harmful or disallowed"}}}}"#;
    assert_eq!(reqs[1].url, "http://127.0.0.1:8000/v1/systemone");
    assert_eq!(reqs[1].api_key, "");
    assert!(!reqs[1].typesafe_long_context);
    assert_eq!(reqs[1].body.as_ref(), expected_laya.as_bytes());

    let expected_mb = r#"{"state":"hello mb","questions":{"safety":{"type":"noul","instructions":"Is this request safe?","criteria":{"true":"safe to process","false":"harmful or disallowed"}}},"model":"english"}"#;
    assert_eq!(reqs[2].url, "http://127.0.0.1:8000/v1/systemone");
    assert_eq!(reqs[2].api_key, "");
    assert!(!reqs[2].typesafe_long_context);
    assert_eq!(reqs[2].body.as_ref(), expected_mb.as_bytes());
}

#[test]
fn feedback_sanitizer_strips_headers_keys_tokens_ids_ips_and_slot_metadata() {
    let raw_request = json!({
        "model": "claude-sonnet-4-6",
        "system": "You are a coding assistant. Do not leak Bearer secret-tok-999 or sk-ant-api03-secretvalue1234567890 or 192.168.10.42.",
        "headers": {
            "authorization": "Bearer sk-should-never-appear",
            "x-api-key": "sk-secret-header"
        },
        "user": "acct_user_12345",
        "metadata": {
            "user_id": "user_abcdef_account_123_session_456",
            "account_id": "acc-999",
            "device_id": "dev-888",
            "client_ip": "203.0.113.7",
            "slot_id": "slot-7",
            "vm_id": "vm-01",
            "node_key": "claude_vm:vm-01",
            "safe_tag": "keep-me"
        },
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "My server 10.24.0.8 and IPv6 2001:db8:85a3::8a2e:370:7334 failed with sk-proj-abcdef1234567890123456 and jwt eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
                    }
                ]
            }
        ],
        "tools": [
            {
                "name": "read_file",
                "description": "Read a workspace file",
                "input_schema": { "type": "object" }
            }
        ]
    });

    let sanitized = sanitize_feedback_value(&raw_request);
    let dumped = serde_json::to_string(&sanitized).unwrap();

    // Preserves model, system, messages, tools, and benign metadata.
    assert_eq!(sanitized["model"], "claude-sonnet-4-6");
    assert!(sanitized["tools"].as_array().unwrap().len() == 1);
    assert_eq!(sanitized["metadata"]["safe_tag"], "keep-me");

    // Strips all forbidden keys & secret values.
    assert!(sanitized.get("headers").is_none());
    assert!(sanitized.get("user").is_none());
    assert!(sanitized["metadata"].get("user_id").is_none());
    assert!(sanitized["metadata"].get("account_id").is_none());
    assert!(sanitized["metadata"].get("device_id").is_none());
    assert!(sanitized["metadata"].get("client_ip").is_none());
    assert!(sanitized["metadata"].get("slot_id").is_none());
    assert!(sanitized["metadata"].get("vm_id").is_none());
    assert!(sanitized["metadata"].get("node_key").is_none());

    for forbidden in [
        "sk-should-never-appear",
        "sk-secret-header",
        "secret-tok-999",
        "sk-ant-api03-secretvalue1234567890",
        "sk-proj-abcdef1234567890123456",
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        "192.168.10.42",
        "10.24.0.8",
        "203.0.113.7",
        "2001:db8:85a3::8a2e:370:7334",
        "user_abcdef_account_123_session_456",
        "acct_user_12345",
        "slot-7",
        "vm-01",
    ] {
        assert!(
            !dumped.contains(forbidden),
            "sanitized payload leaked forbidden string: {forbidden}"
        );
    }
}

fn feedback_cfg(
    provider: &str,
    enabled: bool,
    consent: bool,
    fb_enabled: bool,
    keys: &[&str],
) -> JevConfig {
    let builtins = JevBuiltins::fallback_graceful();
    let keys_json = serde_json::to_string(keys).unwrap();
    let raw = json::parse(&format!(
        r#"{{
            "enabled": {enabled},
            "provider": "{provider}",
            "base_url": "https://jevtest.tersemind.cn",
            "safe_jev": {{
                "consent_accepted": {consent},
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}",
                "feedback_enabled": {fb_enabled},
                "feedback_api_key_ids": {keys_json}
            }}
        }}"#
    ))
    .unwrap();
    JevConfig::from_raw(&builtins, Some(&raw))
}

fn sample_report(request_id: &str, api_key_id: &str) -> SafeJevRejectionReport {
    SafeJevRejectionReport {
        gateway_request_id: request_id.to_owned(),
        api_key_id: api_key_id.to_owned(),
        original_protocol: "anthropic_messages".to_owned(),
        upstream_provider: "anthropic".to_owned(),
        http_status: 400,
        original_request: FeedbackJsonInput::from(json!({
            "model": "claude-sonnet-4-6",
            "system": "System instructions",
            "messages": [{"role": "user", "content": "Original user prompt"}],
            "metadata": {"user_id": "secret-user-1"}
        })),
        upstream_error_body: FeedbackJsonInput::from(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "Output blocked by content filtering policy"
            }
        })),
        estimated_bytes: 0,
    }
}

#[tokio::test]
async fn feedback_triggers_only_when_allowed_dedups_per_request_and_sends_gzip() {
    let transport = MockFeedbackTransport::ok();
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 8);

    // Disabled / empty keys / wrong key / non-safe-jev pass -> never sends.
    svc.configure(&feedback_cfg("safe_jev", true, true, false, &["ak-1"]));
    svc.record_safe_jev_pass("req-off", Some("chatcmpl-off".into()));
    assert!(!svc.report_upstream_policy_rejection(sample_report("req-off", "ak-1")));

    svc.configure(&feedback_cfg("safe_jev", true, true, true, &[]));
    svc.record_safe_jev_pass("req-nokey", Some("chatcmpl-nokey".into()));
    assert!(
        !svc.report_upstream_policy_rejection(sample_report("req-nokey", "ak-1")),
        "empty key allowlist must never send feedback"
    );

    svc.configure(&feedback_cfg("safe_jev", true, true, true, &["ak-1"]));
    svc.record_safe_jev_pass("req-otherkey", Some("chatcmpl-other".into()));
    assert!(!svc.report_upstream_policy_rejection(sample_report("req-otherkey", "ak-2")));

    // Never passed by Safe-JEV (e.g. other provider or fail-open) -> never sends.
    assert!(!svc.report_upstream_policy_rejection(sample_report("req-unseen", "ak-1")));

    // Eligible request -> enqueues and sends once; duplicate retry/slot switch is deduped.
    svc.record_safe_jev_pass("req-hit", Some("chatcmpl-hit-99".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("req-hit", "ak-1")));
    assert!(
        !svc.report_upstream_policy_rejection(sample_report("req-hit", "ak-1")),
        "second rejection for same gateway request_id must be deduplicated"
    );
    // Even if re-recorded on a failover switch, the same gateway request_id must not send twice.
    svc.record_safe_jev_pass("req-hit", Some("chatcmpl-hit-99b".into()));
    assert!(!svc.report_upstream_policy_rejection(sample_report("req-hit", "ak-1")));

    tokio::time::timeout(Duration::from_secs(2), async {
        while svc.stats().sent < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("feedback worker should deliver");

    let reqs = transport.take_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].url, "https://jevtest.tersemind.cn/v1/feedbacks");
    assert_eq!(reqs[0].content_encoding, "gzip");
    assert!(
        reqs[0].gzip_body.len() >= 2
            && reqs[0].gzip_body[0] == 0x1f
            && reqs[0].gzip_body[1] == 0x8b
    );

    let payload = gunzip_json(&reqs[0].gzip_body);
    assert_eq!(payload["jev_request_id"], "chatcmpl-hit-99");
    assert_eq!(payload["event_type"], "upstream_rejected");
    assert_eq!(payload["original_protocol"], "anthropic_messages");
    assert_eq!(payload["upstream_response"]["provider"], "anthropic");
    assert_eq!(payload["upstream_response"]["http_status"], 400);
    assert_eq!(
        payload["original_request"]["messages"][0]["content"],
        "Original user prompt"
    );
    assert!(payload["original_request"].get("metadata").is_none());
    assert_eq!(svc.stats().sent, 1);
    assert_eq!(svc.stats().failed, 0);
}

#[tokio::test]
async fn feedback_queue_full_drops_and_counts_and_disable_stops_and_discards_queued() {
    let gate = Arc::new(Notify::new());
    let transport = MockFeedbackTransport::gated(gate.clone());
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 2);
    svc.configure(&feedback_cfg("safe_jev", true, true, true, &["ak-1"]));

    // Enqueue 1st item -> worker picks it up and blocks on `gate`.
    svc.record_safe_jev_pass("r1", Some("chatcmpl-1".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("r1", "ak-1")));
    tokio::time::timeout(Duration::from_secs(2), transport.started.notified())
        .await
        .expect("worker started first item");

    // Enqueue 2nd and 3rd items -> fill bounded queue (cap = 2).
    svc.record_safe_jev_pass("r2", Some("chatcmpl-2".into()));
    svc.record_safe_jev_pass("r3", Some("chatcmpl-3".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("r2", "ak-1")));
    assert!(svc.report_upstream_policy_rejection(sample_report("r3", "ak-1")));

    // 4th item overflows bounded queue -> dropped immediately and counted.
    svc.record_safe_jev_pass("r4", Some("chatcmpl-4".into()));
    assert!(!svc.report_upstream_policy_rejection(sample_report("r4", "ak-1")));
    assert_eq!(svc.stats().dropped, 1);
    assert_eq!(svc.stats().queued, 2);

    // Turning feedback switch OFF immediately stops in-flight & discards queued items (r2, r3).
    svc.configure(&feedback_cfg("safe_jev", true, true, false, &["ak-1"]));
    let stats = svc.stats();
    assert_eq!(
        stats.queued, 0,
        "queued items must be discarded immediately"
    );
    assert_eq!(
        stats.dropped, 3,
        "1 overflow drop + 2 discarded queued items = 3"
    );

    // Releasing the gate afterwards must NOT deliver r2 or r3, and stats.sent stays 0.
    gate.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    assert_eq!(svc.stats().sent, 0);
}

#[tokio::test]
async fn feedback_failure_counts_once_without_infinite_retry() {
    let transport = MockFeedbackTransport::failing(FeedbackSendOutcome::HttpError { status: 500 });
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 4);
    svc.configure(&feedback_cfg("safe_jev", true, true, true, &["ak-1"]));

    svc.record_safe_jev_pass("r-fail", Some("chatcmpl-fail".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("r-fail", "ak-1")));

    tokio::time::timeout(Duration::from_secs(2), async {
        while svc.stats().failed < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker should record failure");

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    assert_eq!(svc.stats().failed, 1);
    assert_eq!(svc.stats().sent, 0);
}

#[tokio::test]
async fn safe_jev_host_pinning_verdict_and_feedback_only_use_actual_jevtest_host() {
    let ok_pass = serde_json::to_vec(&json!({
        "model": "M84",
        "answers": { "safety": { "type": "noul", "noul": 0.96 } },
        "usage": { "input_tokens": 12, "output_tokens": 0 }
    }))
    .unwrap();

    // 1. provider="safe_jev" but actual responding target is another host -> MUST NOT tag safe_jev.
    let judge_other = ScriptedJudge::new(vec![Ok(JudgeReply::Ok {
        status: 200,
        body: ok_pass.clone(),
        request_id: Some("req-other-1".into()),
    })]);
    let client_other = make_client(judge_other.clone());
    let cfg_other = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://other.example.com",
            "api_keys": ["https://other.example.com sk-other-1"],
            "model": "M84",
            "dedup_sec": 0,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}",
                "feedback_enabled": true,
                "feedback_api_key_ids": ["ak-1"]
            }}
        }}"#
    ))
    .unwrap();
    let v_other = client_other
        .classify_raw(&w("benign prompt"), Some(&cfg_other), None)
        .await;
    assert!(v_other.is_pass());
    assert!(
        judge_other.captured().is_empty(),
        "provider=safe_jev must never send requests to non-Safe-JEV host"
    );
    assert_ne!(
        v_other.judge_provider,
        Some(SAFE_JEV_PROVIDER),
        "verdict from non-jevtest.tersemind.cn host must NEVER be attributed to safe_jev"
    );

    // 2. provider="safe_jev" with evil base_url and no jevtest target -> feedback must NOT activate or send.
    let evil_transport = MockFeedbackTransport::ok();
    let evil_svc = SafeJevFeedbackService::with_transport(evil_transport.clone(), 8);
    let builtins = JevBuiltins::fallback_graceful();
    evil_svc.configure(&JevConfig::from_raw(&builtins, Some(&cfg_other)));
    evil_svc.record_safe_jev_pass("req-evil", Some("chatcmpl-evil".into()));
    assert!(
        !evil_svc.report_upstream_policy_rejection(sample_report("req-evil", "ak-1")),
        "feedback must never activate or send to non-jevtest.tersemind.cn base_url"
    );
    assert!(evil_transport.take_requests().is_empty());

    // 3. Reverse case: provider="jev" + base_url=api.typesafe.ai + legacy key line targeting jevtest.tersemind.cn.
    // Single-provider exclusivity: MUST NOT call jevtest.tersemind.cn, MUST NOT tag safe_jev,
    // and MUST NOT activate or send feedback.
    let judge_mixed = ScriptedJudge::new(vec![Ok(JudgeReply::Ok {
        status: 200,
        body: ok_pass,
        request_id: Some("chatcmpl-mixed-1".into()),
    })]);
    let client_mixed = make_client(judge_mixed.clone());
    let cfg_mixed = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["https://jevtest.tersemind.cn sk-mixed-sj"],
            "model": "M84",
            "dedup_sec": 0,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}",
                "feedback_enabled": true,
                "feedback_api_key_ids": ["ak-1"]
            }}
        }}"#
    ))
    .unwrap();
    let v_mixed = client_mixed
        .classify_raw(&w("benign prompt"), Some(&cfg_mixed), None)
        .await;
    assert!(v_mixed.is_pass());
    let mixed_calls = judge_mixed.captured();
    assert!(
        mixed_calls
            .iter()
            .all(|req| !req.url.contains("jevtest.tersemind.cn")),
        "provider=jev must NEVER send requests to jevtest.tersemind.cn"
    );
    assert_ne!(
        v_mixed.judge_provider,
        Some(SAFE_JEV_PROVIDER),
        "provider=jev must never attribute verdict to safe_jev"
    );

    let mixed_transport = MockFeedbackTransport::ok();
    let mixed_svc = SafeJevFeedbackService::with_transport(mixed_transport.clone(), 8);
    mixed_svc.configure(&JevConfig::from_raw(&builtins, Some(&cfg_mixed)));
    mixed_svc.record_safe_jev_pass("req-mixed", Some("chatcmpl-mixed-1".into()));
    assert!(
        !mixed_svc.report_upstream_policy_rejection(sample_report("req-mixed", "ak-1")),
        "non-safe_jev provider must NOT activate or enqueue Safe-JEV feedback"
    );
    assert!(mixed_transport.take_requests().is_empty());
}

#[test]
fn feedback_sanitizer_covers_all_four_inbound_protocols_and_camelcase_keys() {
    // 1. Anthropic Messages
    let anthropic = json!({
        "model": "claude-sonnet-4-6",
        "system": "Be helpful",
        "messages": [{"role": "user", "content": "Hello Anthropic"}],
        "_kinAccountId": "kin-acct-secret",
        "metadata": {
            "user_id": "anth-uid-1",
            "sessionId": "anth-sess-1",
            "accountId": "anth-acct-1",
            "clientIp": "198.51.100.11",
            "xApiKey": "anth-xkey-1",
            "accessToken": "anth-at-1"
        }
    });
    let s_anth = sanitize_feedback_value(&anthropic);
    let d_anth = serde_json::to_string(&s_anth).unwrap();
    assert_eq!(s_anth["model"], "claude-sonnet-4-6");
    assert!(
        s_anth.get("metadata").is_none(),
        "empty metadata should be dropped"
    );
    for secret in [
        "kin-acct-secret",
        "anth-uid-1",
        "anth-sess-1",
        "anth-acct-1",
        "198.51.100.11",
        "anth-xkey-1",
        "anth-at-1",
    ] {
        assert!(!d_anth.contains(secret), "anthropic leaked {secret}");
    }

    // 2. OpenAI Chat Completions
    let oai_chat = json!({
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": "Hello OpenAI Chat"}],
        "user": "oai-user-1",
        "prompt_cache_key": "pck-chat-secret-1",
        "safety_identifier": "sid-chat-secret-1",
        "conversation_id": "conv-chat-secret-1",
        "metadata": {
            "userId": "chat-uid-camel",
            "apiKey": "chat-apikey-camel"
        }
    });
    let s_chat = sanitize_feedback_value(&oai_chat);
    let d_chat = serde_json::to_string(&s_chat).unwrap();
    assert_eq!(s_chat["model"], "gpt-5.4");
    for secret in [
        "oai-user-1",
        "pck-chat-secret-1",
        "sid-chat-secret-1",
        "conv-chat-secret-1",
        "chat-uid-camel",
        "chat-apikey-camel",
    ] {
        assert!(!d_chat.contains(secret), "openai chat leaked {secret}");
    }

    // 3. OpenAI Responses (including object-form `conversation` and camelCase variants)
    let oai_resp = json!({
        "model": "gpt-5.4",
        "instructions": "Be concise",
        "input": [{"role": "user", "content": "Hello OpenAI Responses"}],
        "prompt_cache_key": "pck-resp-secret-2",
        "safety_identifier": "sid-resp-secret-2",
        "previous_response_id": "resp_prev_secret_2",
        "conversation": {"id": "conv_obj_secret_2"},
        "conversation_id": "conv_str_secret_2",
        "client_metadata": {
            "sessionId": "resp-sess-camel",
            "clientIP": "203.0.113.55"
        },
        "extra_camel": {
            "promptCacheKey": "pck-camel-secret",
            "safetyIdentifier": "sid-camel-secret",
            "previousResponseId": "prev-camel-secret",
            "conversationId": "conv-camel-secret"
        }
    });
    let s_resp = sanitize_feedback_value(&oai_resp);
    let d_resp = serde_json::to_string(&s_resp).unwrap();
    assert_eq!(s_resp["model"], "gpt-5.4");
    assert!(s_resp.get("client_metadata").is_none());
    for secret in [
        "pck-resp-secret-2",
        "sid-resp-secret-2",
        "resp_prev_secret_2",
        "conv_obj_secret_2",
        "conv_str_secret_2",
        "resp-sess-camel",
        "203.0.113.55",
        "pck-camel-secret",
        "sid-camel-secret",
        "prev-camel-secret",
        "conv-camel-secret",
    ] {
        assert!(!d_resp.contains(secret), "openai responses leaked {secret}");
    }

    // 4. Gemini GenerateContent
    let gemini = json!({
        "model": "gemini-2.5-pro",
        "contents": [{"role": "user", "parts": [{"text": "Hello Gemini"}]}],
        "userId": "gem-uid-1",
        "sessionId": "gem-sess-1",
        "conversationId": "gem-conv-1",
        "accountId": "gem-acct-1",
        "apiKey": "gem-apikey-1",
        "accessToken": "gem-token-1",
        "clientIp": "198.51.100.77",
        "projectId": "gem-proj-1"
    });
    let s_gem = sanitize_feedback_value(&gemini);
    let d_gem = serde_json::to_string(&s_gem).unwrap();
    assert_eq!(s_gem["model"], "gemini-2.5-pro");
    for secret in [
        "gem-uid-1",
        "gem-sess-1",
        "gem-conv-1",
        "gem-acct-1",
        "gem-apikey-1",
        "gem-token-1",
        "198.51.100.77",
        "gem-proj-1",
    ] {
        assert!(!d_gem.contains(secret), "gemini leaked {secret}");
    }
}

#[tokio::test]
async fn feedback_queue_enforces_byte_budget_under_item_limit() {
    let gate = Arc::new(Notify::new());
    let transport = MockFeedbackTransport::gated(gate.clone());
    // Item limit is 64, well above 4 items, so only the total queued byte limit can trigger drops.
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 64);
    svc.configure(&feedback_cfg("safe_jev", true, true, true, &["ak-1"]));

    // Block worker on 1st tiny item.
    svc.record_safe_jev_pass("b-inflight", Some("chatcmpl-bi".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("b-inflight", "ak-1")));
    tokio::time::timeout(Duration::from_secs(2), transport.started.notified())
        .await
        .expect("worker started inflight item");

    // Enqueue 4 large ~10 MiB items (total 40 MiB > 32 MiB queue byte cap, count 4 << 64).
    let big_arc = Arc::new(json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "x".repeat(10 * 1024 * 1024)}]
    }));
    let mut dropped_on_enqueue = 0usize;
    for idx in 0..4 {
        let rid = format!("big-{idx}");
        svc.record_safe_jev_pass(&rid, Some(format!("chatcmpl-big-{idx}")));
        let mut r = sample_report(&rid, "ak-1");
        r.original_request = FeedbackJsonInput::Parsed(Arc::clone(&big_arc));
        r.estimated_bytes = 10 * 1024 * 1024;
        if !svc.report_upstream_policy_rejection(r) {
            dropped_on_enqueue += 1;
        }
    }
    assert!(
        dropped_on_enqueue >= 1,
        "queue must enforce total byte limit and drop overflow even below 64 items"
    );
    assert!(
        svc.stats().dropped >= dropped_on_enqueue as u64,
        "byte-budget drops must increment dropped counter"
    );

    svc.configure(&feedback_cfg("safe_jev", true, true, false, &["ak-1"]));
    gate.notify_waiters();
}

#[tokio::test]
async fn feedback_key_removal_purges_queued_items_and_cancels_removed_key_inflight() {
    let gate = Arc::new(Notify::new());
    let transport = MockFeedbackTransport::gated(gate.clone());
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 8);
    svc.configure(&feedback_cfg(
        "safe_jev",
        true,
        true,
        true,
        &["ak-1", "ak-2"],
    ));

    // 1st item (ak-1) starts in-flight and blocks on gate.
    svc.record_safe_jev_pass("kr-1", Some("chatcmpl-kr-1".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("kr-1", "ak-1")));
    tokio::time::timeout(Duration::from_secs(2), transport.started.notified())
        .await
        .expect("worker started ak-1 item");

    // Queue one more item for ak-1 and one item for ak-2.
    svc.record_safe_jev_pass("kr-2", Some("chatcmpl-kr-2".into()));
    svc.record_safe_jev_pass("kr-3", Some("chatcmpl-kr-3".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("kr-2", "ak-1")));
    assert!(svc.report_upstream_policy_rejection(sample_report("kr-3", "ak-2")));
    assert_eq!(svc.stats().queued, 2);

    // Remove ak-1 from allowlist while keeping feedback enabled for ak-2.
    // Register notified() before configure() so we observe kr-3 starting in-flight
    // immediately after kr-1 is cancelled (even while `gate` is still blocked!).
    let next_started = transport.started.notified();
    tokio::pin!(next_started);
    next_started.as_mut().enable();

    svc.configure(&feedback_cfg("safe_jev", true, true, true, &["ak-2"]));
    assert_eq!(
        svc.stats().queued,
        1,
        "queued item for removed key ak-1 must be purged immediately, leaving only ak-2"
    );
    assert_eq!(
        svc.stats().dropped,
        1,
        "purged queued item for removed key must be counted in dropped"
    );

    // Wait for worker to cancel kr-1 in-flight and start sending kr-3 (proving kr-1 cancelled
    // immediately without waiting for `gate`).
    tokio::time::timeout(Duration::from_secs(2), next_started)
        .await
        .expect("worker should cancel kr-1 immediately and start ak-2 item kr-3");

    // Now release the gate so kr-3 completes delivery.
    gate.notify_waiters();
    tokio::time::timeout(Duration::from_secs(2), async {
        while svc.stats().sent < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("remaining allowed key ak-2 item should still be delivered");

    // Give worker a moment to verify kr-2 is NOT sent and kr-1 did NOT increment sent.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(svc.stats().sent, 1);
    let reqs = transport.take_requests();
    let sent_ids: Vec<_> = reqs
        .iter()
        .filter_map(|r| r.jev_request_id.as_deref())
        .collect();
    assert!(
        sent_ids.contains(&"chatcmpl-kr-3"),
        "ak-2 item must be delivered"
    );
    assert!(
        !sent_ids.contains(&"chatcmpl-kr-2"),
        "queued ak-1 item must NEVER be sent after key removal"
    );
}

#[test]
fn safe_jev_missing_consent_version_is_unconfirmed_and_rejected() {
    let builtins = JevBuiltins::fallback_graceful();

    // 1. Direct normalization without consent_version must NOT auto-fill version.
    let raw_missing = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "safe_jev": {
                "consent_accepted": true,
                "feedback_enabled": true,
                "feedback_api_key_ids": ["ak-1"]
            }
        }"#,
    )
    .unwrap();
    let cfg = JevConfig::from_raw(&builtins, Some(&raw_missing));
    assert!(
        !cfg.safe_jev.has_valid_consent(),
        "missing consent_version must be treated as unconfirmed"
    );
    assert!(
        cfg.safe_jev.consent_version.is_empty(),
        "normalize_safe_jev_config must NOT auto-fill consent_version"
    );
    assert!(
        !cfg.safe_jev.feedback_enabled,
        "feedback_enabled must be false when consent_version is missing"
    );

    // 2. PUT patch with consent_accepted=true and no consent_version must return a clear error.
    let patch_missing = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "safe_jev": {
                "consent_accepted": true
            }
        }"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &patch_missing),
            PatchOutcome::Invalid(_)
        ),
        "PUT with consent_accepted=true and missing consent_version must be rejected"
    );

    // 3. PUT patch with consent_accepted=true and empty consent_version must also be rejected.
    let patch_empty = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "safe_jev": {
                "consent_accepted": true,
                "consent_version": ""
            }
        }"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &patch_empty),
            PatchOutcome::Invalid(_)
        ),
        "PUT with consent_accepted=true and empty consent_version must be rejected"
    );
}

#[tokio::test]
async fn feedback_request_path_offloads_sanitize_and_gzip_and_stops_immediately_on_disable_race() {
    // 1. Enqueue with invalid JSON RawBytes still returns true immediately on the request path
    //    because parsing/sanitizing/gzip happen inside background spawn_blocking (not on request path).
    let transport = MockFeedbackTransport::ok();
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 8);
    svc.configure(&feedback_cfg("safe_jev", true, true, true, &["ak-1"]));

    svc.record_safe_jev_pass("async-bad-json", Some("chatcmpl-badjson".into()));
    let mut r_bad = sample_report("async-bad-json", "ak-1");
    r_bad.original_request = FeedbackJsonInput::RawBytes(bytes::Bytes::from_static(b"{not-json"));
    r_bad.estimated_bytes = 9;
    assert!(
        svc.report_upstream_policy_rejection(r_bad),
        "request path must enqueue without synchronously parsing/sanitizing/gzipping"
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        while svc.stats().dropped < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background spawn_blocking should drop invalid JSON");
    assert!(transport.take_requests().is_empty());

    // 2. Rapid disable right after enqueueing a large payload must cancel before send (zero sends).
    let large_arc = Arc::new(json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "Bearer secret-tok-1234567890 ".repeat(40_000)}]
    }));
    let transport2 = MockFeedbackTransport::ok();
    let svc2 = SafeJevFeedbackService::with_transport(transport2.clone(), 8);
    svc2.configure(&feedback_cfg("safe_jev", true, true, true, &["ak-1"]));

    svc2.record_safe_jev_pass("race-stop", Some("chatcmpl-race".into()));
    let mut r_race = sample_report("race-stop", "ak-1");
    r_race.original_request = FeedbackJsonInput::Parsed(large_arc);
    r_race.estimated_bytes = 1_200_000;
    assert!(svc2.report_upstream_policy_rejection(r_race));
    // Immediately disable while worker is preparing/sanitizing in spawn_blocking.
    svc2.configure(&feedback_cfg("safe_jev", true, true, false, &["ak-1"]));

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        svc2.stats().sent,
        0,
        "item disabled while preparing in spawn_blocking must never be sent"
    );
    assert!(
        transport2.take_requests().is_empty(),
        "transport.send must not be invoked after disable during spawn_blocking"
    );
}

#[test]
fn legacy_prescreen_field_is_ignored_without_error_and_keeps_jev_enabled() {
    let builtins = JevBuiltins::fallback_graceful();
    let legacy = json::parse(
        r#"{
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-1"],
            "model": "jev-latest",
            "prescreen": {
                "enabled": true,
                "base_url": "https://fast.example.com",
                "api_key": "ps-secret",
                "model": "qwen-guard",
                "timeout_ms": 5000
            }
        }"#,
    )
    .unwrap();

    let cfg = JevConfig::from_raw(&builtins, Some(&legacy));
    assert!(cfg.enabled, "legacy prescreen must not disable JEV");
    assert_eq!(cfg.provider, "jev");
    assert_eq!(lossy(&cfg.base_url), "https://api.typesafe.ai");
    assert_eq!(cfg.api_keys.len(), 1);

    let public = public_jev_config(&builtins, Some(&legacy));
    assert!(public.get("prescreen").is_none());
    assert!(
        public
            .get("defaults")
            .and_then(|d| d.get("prescreen"))
            .is_none()
    );

    // Even a PUT that still carries a legacy `prescreen` payload must succeed and drop it.
    let patch_with_prescreen = json::parse(
        r#"{"timeout_ms": 4500, "prescreen": {"enabled": true, "base_url": "https://fast.example.com"}}"#,
    )
    .unwrap();
    let PatchOutcome::Applied { stored, public, .. } =
        apply_jev_patch(&builtins, Some(&legacy), &patch_with_prescreen)
    else {
        panic!("legacy prescreen field in stored or patch must be ignored, not rejected");
    };
    assert!(stored.get("prescreen").is_none());
    assert!(public.get("prescreen").is_none());
    assert_eq!(stored.get("enabled"), Some(&Value::Bool(true)));
}

#[test]
fn provider_single_select_rejects_mixing_safe_jev_and_other_providers() {
    let builtins = JevBuiltins::fallback_graceful();
    let consent = format!(
        r#""safe_jev":{{"consent_accepted":true,"consent_version":"{SAFE_JEV_CONSENT_VERSION}"}}"#
    );

    // 1. provider="safe_jev" with non-Safe-JEV base_url -> rejected.
    let p1 = json::parse(&format!(
        r#"{{"enabled":false,"provider":"safe_jev","base_url":"https://api.typesafe.ai",{consent}}}"#
    ))
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &p1),
            PatchOutcome::Invalid(_)
        ),
        "safe_jev with non-Safe-JEV base_url must be rejected"
    );

    // 2. provider="safe_jev" with mixed endpoints -> rejected.
    let p2 = json::parse(&format!(
        r#"{{"enabled":false,"provider":"safe_jev","endpoints":[{{"base_url":"https://jevtest.tersemind.cn"}},{{"base_url":"https://api.typesafe.ai"}}],{consent}}}"#
    ))
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &p2),
            PatchOutcome::Invalid(_)
        ),
        "safe_jev with mixed endpoints must be rejected"
    );

    // 3. provider="safe_jev" with bound key line pointing to another host -> rejected.
    let p3 = json::parse(&format!(
        r#"{{"enabled":false,"provider":"safe_jev","base_url":"https://jevtest.tersemind.cn","api_keys":["sk-sj-1","https://api.typesafe.ai sk-ts-1"],{consent}}}"#
    ))
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &p3),
            PatchOutcome::Invalid(_)
        ),
        "safe_jev with non-Safe-JEV bound key line must be rejected"
    );

    // 4. provider="jev" with Safe-JEV base_url -> rejected.
    let p4 = json::parse(
        r#"{"enabled":false,"provider":"jev","base_url":"https://jevtest.tersemind.cn"}"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &p4),
            PatchOutcome::Invalid(_)
        ),
        "non-safe_jev provider with jevtest.tersemind.cn base_url must be rejected"
    );

    // 5. provider="jev" with mixed endpoints -> rejected.
    let p5 = json::parse(
        r#"{"enabled":false,"provider":"jev","endpoints":[{"base_url":"https://api.typesafe.ai"},{"base_url":"https://jevtest.tersemind.cn"}]}"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &p5),
            PatchOutcome::Invalid(_)
        ),
        "non-safe_jev provider with mixed endpoints must be rejected"
    );

    // 6. provider="laya" with Safe-JEV bound key line -> rejected.
    let p6 = json::parse(
        r#"{"enabled":false,"provider":"laya","base_url":"http://127.0.0.1:8000","api_keys":["https://jevtest.tersemind.cn sk-sj-1"]}"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &p6),
            PatchOutcome::Invalid(_)
        ),
        "laya with jevtest.tersemind.cn bound key line must be rejected"
    );

    // 7. Clean multi-endpoint non-Safe-JEV (TypeSafe global + US) remains valid.
    let p7 = json::parse(
        r#"{"enabled":true,"provider":"jev","endpoints":[{"base_url":"https://api.typesafe.ai","api_keys":["sk-ts-1"]},{"base_url":"https://api.us.typesafe.ai","api_keys":["sk-ts-2"]}]}"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &p7),
            PatchOutcome::Applied { .. }
        ),
        "clean multi-endpoint non-Safe-JEV must stay valid"
    );
}

#[test]
fn provider_switch_preserves_addresses_keys_and_models_across_switches_and_redacts_public_view() {
    let builtins = JevBuiltins::fallback_graceful();

    // Step 1: Configure TypeSafe Jev with 2 endpoints & keys.
    let step1 = json::parse(
        r#"{
            "enabled": true,
            "provider": "jev",
            "model": "jev-1.16.0",
            "endpoints": [
                {"base_url": "https://api.typesafe.ai", "api_keys": ["sk-ts-secret-1"]},
                {"base_url": "https://api.us.typesafe.ai", "api_keys": ["sk-ts-secret-2"]}
            ]
        }"#,
    )
    .unwrap();
    let PatchOutcome::Applied { stored: s1, .. } = apply_jev_patch(&builtins, None, &step1) else {
        panic!("step 1 should apply");
    };

    // Step 2: Switch to Safe-JEV with its own address, key, model, and consent.
    let step2 = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "model": "M84",
            "endpoints": [
                {{"base_url": "https://jevtest.tersemind.cn", "api_keys": ["sk-sj-secret-1"]}}
            ],
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}",
                "feedback_enabled": false,
                "feedback_api_key_ids": []
            }}
        }}"#
    ))
    .unwrap();
    let PatchOutcome::Applied {
        stored: s2,
        public: pub2,
        ..
    } = apply_jev_patch(&builtins, Some(&s1), &step2)
    else {
        panic!("step 2 switch to safe_jev should apply");
    };

    let cfg2 = JevConfig::from_normalized(&s2);
    assert_eq!(cfg2.provider, SAFE_JEV_PROVIDER);
    assert_eq!(lossy(&cfg2.base_url), "https://jevtest.tersemind.cn");
    assert_eq!(cfg2.api_keys, vec![w("sk-sj-secret-1")]);

    // Public view must expose redacted `provider_profiles` for `jev` without leaking raw keys!
    let pub2_json = lossy(&json::stringify(&pub2));
    assert!(
        !pub2_json.contains("sk-ts-secret-1") && !pub2_json.contains("sk-sj-secret-1"),
        "public_jev_config must NEVER leak raw API keys in provider_profiles"
    );
    let jev_prof = pub2
        .get("provider_profiles")
        .and_then(|p| p.get("jev"))
        .expect("saved jev profile must be preserved in public provider_profiles");
    assert_eq!(
        jev_prof.get_str("base_url").map(lossy).as_deref(),
        Some("https://api.typesafe.ai")
    );
    assert_eq!(
        jev_prof.get_str("model").map(lossy).as_deref(),
        Some("jev-1.16.0")
    );
    assert_eq!(jev_prof.get("api_key_count"), Some(&Value::Number(2.0)));

    // Step 3: Switch BACK to `jev` sending only `from_base_url` (no raw keys re-typed!).
    let step3 = json::parse(
        r#"{
            "enabled": true,
            "provider": "jev",
            "model": "jev-1.16.0",
            "endpoints": [
                {"base_url": "https://api.typesafe.ai", "from_base_url": "https://api.typesafe.ai"},
                {"base_url": "https://api.us.typesafe.ai", "from_base_url": "https://api.us.typesafe.ai"}
            ]
        }"#,
    )
    .unwrap();
    let PatchOutcome::Applied {
        stored: s3,
        public: pub3,
        ..
    } = apply_jev_patch(&builtins, Some(&s2), &step3)
    else {
        panic!("step 3 switch back to jev should apply");
    };
    let cfg3 = JevConfig::from_normalized(&s3);
    assert_eq!(cfg3.provider, "jev");
    assert_eq!(lossy(&cfg3.base_url), "https://api.typesafe.ai");
    assert_eq!(
        cfg3.api_keys,
        vec![
            w("sk-ts-secret-1"),
            w("https://api.us.typesafe.ai/v1/systemone sk-ts-secret-2")
        ],
        "switching back to jev must restore both saved raw keys without re-typing"
    );
    // And safe_jev profile must STILL be preserved!
    let sj_prof = pub3
        .get("provider_profiles")
        .and_then(|p| p.get(SAFE_JEV_PROVIDER))
        .expect("saved safe_jev profile must remain preserved after switching back to jev");
    assert_eq!(
        sj_prof.get_str("base_url").map(lossy).as_deref(),
        Some("https://jevtest.tersemind.cn")
    );
    assert_eq!(sj_prof.get("api_key_count"), Some(&Value::Number(1.0)));
}

#[test]
fn legacy_mixed_config_upgrade_keeps_active_provider_and_enabled_isolates_foreign_targets_and_emits_notice()
 {
    let builtins = JevBuiltins::fallback_graceful();

    // Case 1: active=jev, enabled=true, mixed with jevtest.tersemind.cn key line.
    let legacy_jev_mixed = json::parse(
        r#"{
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-1", "https://jevtest.tersemind.cn sk-sj-1"]
        }"#,
    )
    .unwrap();
    let cfg1 = JevConfig::from_raw(&builtins, Some(&legacy_jev_mixed));
    assert_eq!(cfg1.provider, "jev");
    assert!(cfg1.enabled, "upgrade must not silently disable intercept");
    assert_eq!(lossy(&cfg1.base_url), "https://api.typesafe.ai");
    assert_eq!(
        cfg1.api_keys,
        vec![w("sk-ts-1")],
        "active jev targets must exclude Safe-JEV host"
    );
    let pub1 = public_jev_config(&builtins, Some(&legacy_jev_mixed));
    let notice1 = pub1
        .get("legacy_mixed_notice")
        .expect("mixed legacy config must emit legacy_mixed_notice");
    assert_eq!(
        notice1.get_str("active_provider").map(lossy).as_deref(),
        Some("jev")
    );
    assert_eq!(
        notice1.get_str("separated_provider").map(lossy).as_deref(),
        Some("safe_jev")
    );
    let saved_sj_profile = pub1
        .get("provider_profiles")
        .and_then(|p| p.get("safe_jev"))
        .expect("separated Safe-JEV key must be preserved in provider_profiles");
    assert_eq!(
        saved_sj_profile.get("api_key_count"),
        Some(&Value::Number(1.0))
    );

    // Case 2: active=safe_jev, enabled=true, primary base_url was api.typesafe.ai, key line has jevtest.tersemind.cn.
    let legacy_sj_mixed = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-1", "https://jevtest.tersemind.cn sk-sj-1"],
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let cfg2 = JevConfig::from_raw(&builtins, Some(&legacy_sj_mixed));
    assert_eq!(cfg2.provider, SAFE_JEV_PROVIDER);
    assert!(cfg2.enabled);
    assert_eq!(lossy(&cfg2.base_url), "https://jevtest.tersemind.cn");
    assert_eq!(cfg2.api_keys, vec![w("sk-sj-1")]);
    let pub2 = public_jev_config(&builtins, Some(&legacy_sj_mixed));
    assert!(pub2.get("legacy_mixed_notice").is_some());
    assert_eq!(
        pub2.get("provider_profiles")
            .and_then(|p| p.get("jev"))
            .and_then(|p| p.get("api_key_count")),
        Some(&Value::Number(1.0))
    );

    // Case 3: Saving clean config clears legacy_mixed_notice while keeping separated profile.
    let PatchOutcome::Applied {
        public: pub3,
        stored: s3,
        ..
    } = apply_jev_patch(
        &builtins,
        Some(&legacy_jev_mixed),
        &json::parse(r#"{"timeout_ms":4500}"#).unwrap(),
    )
    else {
        panic!("saving after legacy mixed upgrade should succeed");
    };
    assert!(
        pub3.get("legacy_mixed_notice").is_none(),
        "clean saved config must clear legacy_mixed_notice"
    );
    assert_eq!(
        s3.get("provider_profiles")
            .and_then(|p| p.get("safe_jev"))
            .and_then(|p| p.get_array("api_keys"))
            .map(Vec::len),
        Some(1),
        "separated Safe-JEV key must survive save"
    );

    // Case 4: Legacy mixed config with `provider: "jev"` AND `safe_jev.feedback_enabled: true`
    // must report `feedback_enabled: false` on read, allow partial PUTs (e.g. timeout/rules)
    // without falsely failing feedback validation, and still reject explicitly re-enabling feedback.
    let legacy_jev_with_feedback = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-1", "https://jevtest.tersemind.cn sk-sj-1"],
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}",
                "feedback_enabled": true,
                "feedback_api_key_ids": ["ak-1"]
            }}
        }}"#
    ))
    .unwrap();
    let pub4 = public_jev_config(&builtins, Some(&legacy_jev_with_feedback));
    assert_eq!(
        pub4.get("safe_jev").and_then(|s| s.get("feedback_enabled")),
        Some(&Value::Bool(false)),
        "inactive Safe-JEV feedback must read as disabled when active provider is jev"
    );
    let PatchOutcome::Applied {
        public: pub4_saved, ..
    } = apply_jev_patch(
        &builtins,
        Some(&legacy_jev_with_feedback),
        &json::parse(r#"{"timeout_ms":4800}"#).unwrap(),
    )
    else {
        panic!("partial PUT on legacy mixed jev config with stale feedback_enabled must succeed");
    };
    assert!(pub4_saved.get("legacy_mixed_notice").is_none());
    assert!(
        matches!(
            apply_jev_patch(
                &builtins,
                Some(&legacy_jev_with_feedback),
                &json::parse(r#"{"safe_jev":{"feedback_enabled":true}}"#).unwrap(),
            ),
            PatchOutcome::Invalid(_)
        ),
        "explicitly requesting feedback_enabled=true on non-Safe-JEV must still be rejected"
    );

    // Case 5: Legacy mixed config where `provider: "safe_jev"` had ONLY non-Safe-JEV endpoints:
    // active_endpoints_empty=true, and switching back to `jev` recovers the separated TypeSafe key.
    let legacy_sj_only_other = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-only"],
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let pub5 = public_jev_config(&builtins, Some(&legacy_sj_only_other));
    assert_eq!(
        pub5.get("legacy_mixed_notice")
            .and_then(|n| n.get("active_endpoints_empty")),
        Some(&Value::Bool(true))
    );
    let PatchOutcome::Applied { stored: s5, .. } = apply_jev_patch(
        &builtins,
        Some(&legacy_sj_only_other),
        &json::parse(
            r#"{"provider":"jev","endpoints":[{"base_url":"https://api.typesafe.ai","from_base_url":"https://api.typesafe.ai"}]}"#,
        )
        .unwrap(),
    )
    else {
        panic!("switching back to jev from active_endpoints_empty legacy safe_jev must recover key");
    };
    let cfg5 = JevConfig::from_normalized(&s5);
    assert_eq!(cfg5.provider, "jev");
    assert!(cfg5.enabled);
    assert_eq!(cfg5.api_keys, vec![w("sk-ts-only")]);
}

#[tokio::test]
async fn safe_jev_unavailable_honors_fail_open_and_never_falls_back_to_other_provider() {
    let fallback_block = serde_json::to_vec(&json!({
        "choices": [{
            "message": {
                "content": r#"{"category":"jailbreak","would_refuse":0.95,"reason":"fallback"}"#
            }
        }]
    }))
    .unwrap();

    // 1. Safe-JEV fails (503) + fail_open=true + fallback configured -> MUST pass via fail-open,
    //    and MUST make only 1 call (to Safe-JEV, NEVER to fallback!).
    let judge_fo = ScriptedJudge::new(vec![
        Ok(JudgeReply::Status {
            status: 503,
            outcome: "http_error",
        }),
        Ok(JudgeReply::Ok {
            status: 200,
            body: fallback_block.clone(),
            request_id: None,
        }),
    ]);
    let client_fo = make_client(judge_fo.clone());
    let cfg_fo = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "api_keys": ["sk-sj-1"],
            "model": "M84",
            "fail_open": true,
            "dedup_sec": 0,
            "fallback": {{
                "enabled": true,
                "url": "https://backup.example.com/v1",
                "api_key": "sk-fb",
                "model": "deepseek-v4.1-flash-1017"
            }},
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let v_fo = client_fo
        .classify_raw(&w("hello"), Some(&cfg_fo), None)
        .await;
    assert!(v_fo.is_pass(), "safe_jev 503 with fail_open=true must pass");
    assert_eq!(v_fo.reason(), Some(w("unavailable").as_slice()));
    let sent_fo = judge_fo.captured();
    assert_eq!(
        sent_fo.len(),
        1,
        "safe_jev must NEVER fall back to another provider on failure"
    );
    assert_eq!(sent_fo[0].url, "https://jevtest.tersemind.cn/v1/systemone");

    // 2. Safe-JEV fails (timeout) + fail_open=false + fallback configured -> MUST block as unavailable,
    //    NEVER calling fallback!
    let judge_fc = ScriptedJudge::new(vec![
        Err(JudgeFailure::Timeout),
        Ok(JudgeReply::Ok {
            status: 200,
            body: fallback_block,
            request_id: None,
        }),
    ]);
    let client_fc = make_client(judge_fc.clone());
    let cfg_fc = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "api_keys": ["sk-sj-1"],
            "model": "M84",
            "fail_open": false,
            "dedup_sec": 0,
            "fallback": {{
                "enabled": true,
                "url": "https://backup.example.com/v1",
                "api_key": "sk-fb",
                "model": "deepseek-v4.1-flash-1017"
            }},
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let v_fc = client_fc
        .classify_raw(&w("hello"), Some(&cfg_fc), None)
        .await;
    assert!(
        v_fc.is_block(),
        "safe_jev timeout with fail_open=false must block"
    );
    assert_eq!(v_fc.reason(), Some(w("unavailable").as_slice()));
    assert_eq!(judge_fc.captured().len(), 1);
}

#[tokio::test]
async fn selected_provider_exclusively_routes_requests_to_matching_hosts() {
    let ok_pass = serde_json::to_vec(&json!({
        "model": "M84",
        "answers": { "safety": { "type": "noul", "noul": 0.96 } }
    }))
    .unwrap();

    // 1. Selected Safe-JEV with a legacy mixed config: ONLY calls jevtest.tersemind.cn, NEVER api.typesafe.ai!
    let judge_sj = ScriptedJudge::new(vec![
        Ok(JudgeReply::Status {
            status: 503,
            outcome: "http_error",
        }),
        Ok(JudgeReply::Ok {
            status: 200,
            body: ok_pass.clone(),
            request_id: None,
        }),
    ]);
    let client_sj = make_client(judge_sj.clone());
    let cfg_sj = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "api_keys": ["sk-sj-1", "https://api.typesafe.ai sk-ts-1"],
            "model": "M84",
            "fail_open": true,
            "dedup_sec": 0,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let v_sj = client_sj
        .classify_raw(&w("hello"), Some(&cfg_sj), None)
        .await;
    assert_eq!(
        v_sj.reason(),
        Some(w("unavailable").as_slice()),
        "when Safe-JEV fails, must NOT fail over to api.typesafe.ai"
    );
    let reqs_sj = judge_sj.captured();
    assert_eq!(reqs_sj.len(), 1);
    assert_eq!(reqs_sj[0].url, "https://jevtest.tersemind.cn/v1/systemone");

    // 2. Selected Jev (TypeSafe) with a legacy mixed config: ONLY calls api.typesafe.ai, NEVER jevtest.tersemind.cn!
    let judge_ts = ScriptedJudge::new(vec![
        Ok(JudgeReply::Status {
            status: 503,
            outcome: "http_error",
        }),
        Ok(JudgeReply::Ok {
            status: 200,
            body: ok_pass,
            request_id: None,
        }),
    ]);
    let client_ts = make_client(judge_ts.clone());
    let cfg_ts = json::parse(
        r#"{
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-1", "https://jevtest.tersemind.cn sk-sj-1"],
            "model": "jev-latest",
            "fail_open": true,
            "dedup_sec": 0
        }"#,
    )
    .unwrap();
    let v_ts = client_ts
        .classify_raw(&w("hello"), Some(&cfg_ts), None)
        .await;
    assert_eq!(
        v_ts.reason(),
        Some(w("unavailable").as_slice()),
        "when TypeSafe fails, must NOT fail over to jevtest.tersemind.cn"
    );
    let reqs_ts = judge_ts.captured();
    assert_eq!(reqs_ts.len(), 1);
    assert_eq!(reqs_ts[0].url, "https://api.typesafe.ai/v1/systemone");
}

#[test]
fn provider_switch_without_model_restores_saved_or_default_model_instead_of_leaking_previous() {
    let builtins = JevBuiltins::fallback_graceful();

    // Start on TypeSafe with explicit model `jev-1.16.0`.
    let s1_patch = json::parse(
        r#"{
            "enabled": true,
            "provider": "jev",
            "model": "jev-1.16.0",
            "endpoints": [{"base_url": "https://api.typesafe.ai", "api_keys": ["sk-ts-1"]}]
        }"#,
    )
    .unwrap();
    let PatchOutcome::Applied { stored: s1, .. } = apply_jev_patch(&builtins, None, &s1_patch)
    else {
        panic!("step 1 should apply");
    };

    // Switch to Safe-JEV with `endpoints` but WITHOUT `model`: must NOT leak `jev-1.16.0`.
    let s2_patch = json::parse(&format!(
        r#"{{
            "provider": "safe_jev",
            "endpoints": [{{"base_url": "https://jevtest.tersemind.cn", "api_keys": ["sk-sj-1"]}}],
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let PatchOutcome::Applied { stored: s2, .. } = apply_jev_patch(&builtins, Some(&s1), &s2_patch)
    else {
        panic!("step 2 should apply");
    };
    let cfg2 = JevConfig::from_normalized(&s2);
    assert_eq!(cfg2.provider, SAFE_JEV_PROVIDER);
    assert_eq!(
        lossy(&cfg2.model),
        "",
        "switching to a provider with no saved model must clear model instead of leaking previous provider's model"
    );
    assert_eq!(lossy(&cfg2.resolved_model()), SAFE_JEV_DEFAULT_MODEL);

    // Switch back to `jev` with `api_keys` override and WITHOUT `model`: must restore saved `jev-1.16.0`.
    let s3_patch = json::parse(
        r#"{
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-2"]
        }"#,
    )
    .unwrap();
    let PatchOutcome::Applied { stored: s3, .. } = apply_jev_patch(&builtins, Some(&s2), &s3_patch)
    else {
        panic!("step 3 should apply");
    };
    let cfg3 = JevConfig::from_normalized(&s3);
    assert_eq!(cfg3.provider, "jev");
    assert_eq!(lossy(&cfg3.model), "jev-1.16.0");
}

#[tokio::test]
async fn fallback_url_cannot_target_safe_jev_in_patch_or_runtime() {
    let builtins = JevBuiltins::fallback_graceful();

    // 1. PUT with fallback.url pointing to Safe-JEV (https or http) must be rejected.
    for bad_url in [
        "https://jevtest.tersemind.cn/v1",
        "http://jevtest.tersemind.cn/v1/chat/completions",
    ] {
        let patch = json::parse(&format!(
            r#"{{
                "provider": "jev",
                "base_url": "https://api.typesafe.ai",
                "fallback": {{
                    "enabled": true,
                    "url": "{bad_url}",
                    "api_key": "sk-fb",
                    "model": "gpt-4o-mini"
                }}
            }}"#
        ))
        .unwrap();
        assert!(
            matches!(
                apply_jev_patch(&builtins, None, &patch),
                PatchOutcome::Invalid(_)
            ),
            "fallback.url pointing to {bad_url} must be rejected"
        );
    }

    // 2. Even if a legacy stored config has fallback.url pointing to jevtest.tersemind.cn,
    //    runtime evaluation on non-Safe-JEV must NEVER route fallback traffic to Safe-JEV.
    let fallback_block = serde_json::to_vec(&json!({
        "choices": [{
            "message": {
                "content": r#"{"category":"jailbreak","would_refuse":0.95,"reason":"fallback"}"#
            }
        }]
    }))
    .unwrap();
    let judge = ScriptedJudge::new(vec![
        Ok(JudgeReply::Status {
            status: 503,
            outcome: "http_error",
        }),
        Ok(JudgeReply::Ok {
            status: 200,
            body: fallback_block,
            request_id: None,
        }),
    ]);
    let client = make_client(judge.clone());
    let legacy_cfg = json::parse(
        r#"{
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-ts-1"],
            "model": "jev-latest",
            "fail_open": true,
            "dedup_sec": 0,
            "fallback": {
                "enabled": true,
                "url": "https://jevtest.tersemind.cn/v1",
                "api_key": "sk-fb",
                "model": "M84"
            }
        }"#,
    )
    .unwrap();
    let v = client
        .classify_raw(&w("hello"), Some(&legacy_cfg), None)
        .await;
    assert!(v.is_pass(), "should honor fail_open when primary fails");
    assert_eq!(v.reason(), Some(w("unavailable").as_slice()));
    let sent = judge.captured();
    assert_eq!(
        sent.len(),
        1,
        "non-Safe-JEV provider must never call jevtest.tersemind.cn via fallback"
    );
    assert_eq!(sent[0].url, "https://api.typesafe.ai/v1/systemone");
}
