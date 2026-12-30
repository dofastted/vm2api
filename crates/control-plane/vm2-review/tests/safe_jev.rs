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
use vm2_jscompat::string::w;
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
    FeedbackFuture, FeedbackHttpRequest, FeedbackSendOutcome, FeedbackTransport,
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
        original_request: json!({
            "model": "claude-sonnet-4-6",
            "system": "System instructions",
            "messages": [{"role": "user", "content": "Original user prompt"}],
            "metadata": {"user_id": "secret-user-1"}
        }),
        upstream_error_body: json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "Output blocked by content filtering policy"
            }
        }),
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
