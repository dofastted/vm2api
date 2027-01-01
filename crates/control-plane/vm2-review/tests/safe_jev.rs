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

const TEST_FAKE_BUILTIN_KEY: &str = "sk-fake-safe-jev-builtin-test-only";

fn builtins_with_fake_key() -> JevBuiltins {
    JevBuiltins::fallback_graceful().with_safe_jev_builtin_api_key(Some(TEST_FAKE_BUILTIN_KEY))
}

fn make_client(transport: Arc<dyn JudgeTransport>) -> JevClient {
    make_client_with_builtins(Arc::new(builtins_with_fake_key()), transport)
}

fn make_client_with_builtins(
    builtins: Arc<JevBuiltins>,
    transport: Arc<dyn JudgeTransport>,
) -> JevClient {
    JevClient::new(
        builtins,
        transport,
        Arc::new(NoUsageSink),
        FailureWatch::new(),
        Arc::new(FixedClock(1_700_000_000_000)),
        ClientOptions::default(),
    )
}

fn safe_jev_enabled_config(_base_url: &str, dedup_sec: i64) -> Value {
    json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "dedup_sec": {dedup_sec},
            "fail_open": true,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap()
}

#[test]
fn safe_jev_preset_defaults_do_not_change_existing_default_and_consent_text_matches_spec() {
    let builtins = builtins_with_fake_key();
    let cfg = JevConfig::from_raw(&builtins, None);
    assert_eq!(cfg.provider, "jev");
    assert!(!cfg.enabled);
    assert!(!cfg.auto_probe);
    assert!(!cfg.safe_jev.consent_accepted);

    let preset = POLICY_PROVIDERS
        .iter()
        .find(|p| p.0 == SAFE_JEV_PROVIDER)
        .expect("safe_jev preset registered");
    assert!(preset.1.contains("测试用"));
    assert_eq!(preset.2, SAFE_JEV_DEFAULT_MODEL);
    assert_eq!(preset.3, SAFE_JEV_DEFAULT_BASE_URL);

    assert!(SAFE_JEV_CONSENT_TEXT.contains("jevtest.tersemind.cn"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("Anthropic"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("完整对话"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("系统提示"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("工具内容"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("上游报错"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("训练"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("不能单独关闭"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("审核范围"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("下游"));
    assert!(SAFE_JEV_CONSENT_TEXT.contains("无法撤回"));

    let public = public_jev_config(&builtins, None);
    assert_eq!(public.get_str("provider"), Some(w("jev").as_slice()));
    let sj = public.get("safe_jev").expect("public safe_jev metadata");
    assert_eq!(sj.get("consent_accepted"), Some(&Value::Bool(false)));
    assert_eq!(sj.get("feedback_active"), Some(&Value::Bool(false)));
    assert_eq!(sj.get("builtin_key_configured"), Some(&Value::Bool(true)));
    assert_eq!(
        sj.get_str("consent_required_version"),
        Some(w(SAFE_JEV_CONSENT_VERSION).as_slice())
    );
    let dumped_public = lossy(&json::stringify(&public));
    assert!(
        !dumped_public.contains(TEST_FAKE_BUILTIN_KEY)
            && !dumped_public.contains("sk-fake")
            && !dumped_public.contains("test-only"),
        "public_jev_config must NEVER leak builtin key or masked chars"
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
    let builtins = builtins_with_fake_key();

    let no_consent = json::parse(r#"{"enabled":true,"provider":"safe_jev"}"#).unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &no_consent),
            PatchOutcome::Invalid(_)
        ),
        "must reject enabling safe_jev without consent"
    );

    let disguised = json::parse(
        r#"{"enabled":true,"provider":"jev","base_url":"https://jevtest.tersemind.cn"}"#,
    )
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &disguised),
            PatchOutcome::Invalid(_)
        ),
        "must reject targeting jevtest.tersemind.cn under non-safe_jev provider"
    );

    let bad_ver = json::parse(
        r#"{"enabled":true,"provider":"safe_jev","safe_jev":{"consent_accepted":true,"consent_version":"safe-jev-test-v1"}}"#,
    )
    .unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, None, &bad_ver),
        PatchOutcome::Invalid(_)
    ));

    let draft_disabled = json::parse(r#"{"enabled":false,"provider":"safe_jev"}"#).unwrap();
    let PatchOutcome::Applied { stored, .. } = apply_jev_patch(&builtins, None, &draft_disabled)
    else {
        panic!("saving disabled safe_jev draft should succeed");
    };
    let later_enable = json::parse(r#"{"enabled":true}"#).unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, Some(&stored), &later_enable),
        PatchOutcome::Invalid(_)
    ));

    let ok_enable = json::parse(&format!(
        r#"{{"enabled":true,"provider":"safe_jev","safe_jev":{{"consent_accepted":true,"consent_version":"{SAFE_JEV_CONSENT_VERSION}"}}}}"#
    ))
    .unwrap();
    let PatchOutcome::Applied { stored, public, .. } = apply_jev_patch(&builtins, None, &ok_enable)
    else {
        panic!("expected safe_jev with consent to apply");
    };
    let cfg = JevConfig::from_normalized(&stored);
    assert_eq!(cfg.provider, SAFE_JEV_PROVIDER);
    assert!(cfg.enabled);
    assert!(cfg.safe_jev.has_valid_consent());
    assert_eq!(lossy(&cfg.base_url), SAFE_JEV_DEFAULT_BASE_URL);
    assert!(cfg.api_keys.is_empty());
    assert_eq!(lossy(&cfg.model), SAFE_JEV_DEFAULT_MODEL);
    assert_eq!(
        public
            .get("safe_jev")
            .and_then(|v| v.get("consent_accepted")),
        Some(&Value::Bool(true))
    );
    assert_eq!(
        public
            .get("safe_jev")
            .and_then(|v| v.get("feedback_active")),
        Some(&Value::Bool(true))
    );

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

    let q16_plus_custom = json::parse(&format!(
        r#"{{"questions":{},"safety_instruction":"extra custom question"}}"#,
        make_qs(16)
    ))
    .unwrap();
    assert!(matches!(
        apply_jev_patch(&builtins, Some(&stored), &q16_plus_custom),
        PatchOutcome::Invalid(_)
    ));

    let jev_q20 = json::parse(&format!(
        r#"{{"provider":"jev","base_url":"https://api.typesafe.ai","questions":{}}}"#,
        make_qs(20)
    ))
    .unwrap();
    assert!(validate_jev_patch(&builtins, &jev_q20).is_empty());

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
                retry_after_ms: None,
                status: 401,
                outcome: "http_error",
            }),
        ),
        (
            "422",
            Ok(JudgeReply::Status {
                retry_after_ms: None,
                status: 422,
                outcome: "http_error",
            }),
        ),
        (
            "429",
            Ok(JudgeReply::Status {
                retry_after_ms: None,
                status: 429,
                outcome: "http_error",
            }),
        ),
        (
            "500",
            Ok(JudgeReply::Status {
                retry_after_ms: None,
                status: 500,
                outcome: "http_error",
            }),
        ),
        (
            "503",
            Ok(JudgeReply::Status {
                retry_after_ms: None,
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
            "dedup_sec": 0,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }},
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

fn feedback_cfg(provider: &str, enabled: bool, consent: bool, consent_version: &str) -> JevConfig {
    let builtins = builtins_with_fake_key();
    let raw = json::parse(&format!(
        r#"{{
            "enabled": {enabled},
            "provider": "{provider}",
            "safe_jev": {{
                "consent_accepted": {consent},
                "consent_version": "{consent_version}"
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
async fn feedback_auto_activates_with_v2_consent_dedups_per_request_and_sends_gzip() {
    let transport = MockFeedbackTransport::ok();
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 8);

    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", false, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );
    svc.record_safe_jev_pass("req-off", Some("chatcmpl-off".into()));
    assert!(!svc.report_upstream_policy_rejection(sample_report("req-off", "ak-1")));

    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, "safe-jev-test-v1"),
        true,
    );
    svc.record_safe_jev_pass("req-old-v1", Some("chatcmpl-v1".into()));
    assert!(
        !svc.report_upstream_policy_rejection(sample_report("req-old-v1", "ak-1")),
        "old v1 consent must never send feedback"
    );

    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        false,
    );
    svc.record_safe_jev_pass("req-nokey", Some("chatcmpl-nokey".into()));
    assert!(
        !svc.report_upstream_policy_rejection(sample_report("req-nokey", "ak-1")),
        "missing builtin key must never send feedback"
    );

    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );
    assert!(!svc.report_upstream_policy_rejection(sample_report("req-unseen", "ak-1")));

    svc.record_safe_jev_pass("req-hit", Some("chatcmpl-hit-99".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("req-hit", "any-downstream-key")));
    assert!(
        !svc.report_upstream_policy_rejection(sample_report("req-hit", "any-downstream-key")),
        "second rejection for same gateway request_id must be deduplicated"
    );
    svc.record_safe_jev_pass("req-hit", Some("chatcmpl-hit-99b".into()));
    assert!(!svc.report_upstream_policy_rejection(sample_report("req-hit", "any-downstream-key")));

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
async fn feedback_queue_full_drops_and_counts_and_disable_or_switch_stops_and_discards_queued() {
    let gate = Arc::new(Notify::new());
    let transport = MockFeedbackTransport::gated(gate.clone());
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 2);
    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );

    svc.record_safe_jev_pass("r1", Some("chatcmpl-1".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("r1", "ak-1")));
    tokio::time::timeout(Duration::from_secs(2), transport.started.notified())
        .await
        .expect("worker started first item");

    svc.record_safe_jev_pass("r2", Some("chatcmpl-2".into()));
    svc.record_safe_jev_pass("r3", Some("chatcmpl-3".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("r2", "ak-1")));
    assert!(svc.report_upstream_policy_rejection(sample_report("r3", "ak-1")));

    svc.record_safe_jev_pass("r4", Some("chatcmpl-4".into()));
    assert!(!svc.report_upstream_policy_rejection(sample_report("r4", "ak-1")));
    assert_eq!(svc.stats().dropped, 1);
    assert_eq!(svc.stats().queued, 2);

    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", false, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );
    let stats = svc.stats();
    assert_eq!(
        stats.queued, 0,
        "queued items must be discarded immediately"
    );
    assert_eq!(
        stats.dropped, 3,
        "1 overflow drop + 2 discarded queued items = 3"
    );

    gate.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    assert_eq!(svc.stats().sent, 0);

    // Switching provider away from safe_jev must also stop and discard immediately.
    let gate2 = Arc::new(Notify::new());
    let transport2 = MockFeedbackTransport::gated(gate2.clone());
    let svc2 = SafeJevFeedbackService::with_transport(transport2.clone(), 4);
    svc2.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );
    svc2.record_safe_jev_pass("sw-1", Some("chatcmpl-sw-1".into()));
    assert!(svc2.report_upstream_policy_rejection(sample_report("sw-1", "ak-1")));
    tokio::time::timeout(Duration::from_secs(2), transport2.started.notified())
        .await
        .expect("worker started sw-1");
    svc2.record_safe_jev_pass("sw-2", Some("chatcmpl-sw-2".into()));
    assert!(svc2.report_upstream_policy_rejection(sample_report("sw-2", "ak-1")));
    assert_eq!(svc2.stats().queued, 1);

    svc2.configure_with_builtin_key(
        &feedback_cfg("jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );
    assert_eq!(svc2.stats().queued, 0);
    assert_eq!(svc2.stats().dropped, 1);
    gate2.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(svc2.stats().sent, 0);
}

#[tokio::test]
async fn feedback_failure_counts_once_without_infinite_retry() {
    let transport = MockFeedbackTransport::failing(FeedbackSendOutcome::HttpError { status: 500 });
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 4);
    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );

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
async fn safe_jev_host_pinning_ignores_injected_url_and_key_and_uses_builtin_only() {
    let ok_pass = serde_json::to_vec(&json!({
        "model": "M84",
        "answers": { "safety": { "type": "noul", "noul": 0.96 } },
        "usage": { "input_tokens": 12, "output_tokens": 0 }
    }))
    .unwrap();

    // 1. Even if a stored config or caller injects evil base_url / api_keys / model for safe_jev,
    //    runtime ignores them and ONLY sends to https://jevtest.tersemind.cn/v1/systemone with
    //    the builtin key and model M84.
    let judge = ScriptedJudge::new(vec![Ok(JudgeReply::Ok {
        status: 200,
        body: ok_pass.clone(),
        request_id: Some("req-pinned-1".into()),
    })]);
    let client = make_client(judge.clone());
    let cfg_injected = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://other.example.com",
            "api_keys": ["https://other.example.com sk-other-1"],
            "model": "evil-model",
            "dedup_sec": 0,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let v = client
        .classify_raw(&w("benign prompt"), Some(&cfg_injected), None)
        .await;
    assert!(v.is_pass());
    assert_eq!(v.judge_provider, Some(SAFE_JEV_PROVIDER));
    let sent = judge.captured();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url, "https://jevtest.tersemind.cn/v1/systemone");
    assert_eq!(sent[0].api_key, TEST_FAKE_BUILTIN_KEY);
    let body_json: JsonValue = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body_json["model"], "M84");

    // 2. Reverse case: provider="jev" + legacy key line targeting jevtest.tersemind.cn.
    //    MUST NOT call jevtest.tersemind.cn, MUST NOT tag safe_jev, MUST NOT activate feedback.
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
            "model": "jev-latest",
            "dedup_sec": 0,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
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
    assert_ne!(v_mixed.judge_provider, Some(SAFE_JEV_PROVIDER));

    let builtins = builtins_with_fake_key();
    let mixed_transport = MockFeedbackTransport::ok();
    let mixed_svc = SafeJevFeedbackService::with_transport(mixed_transport.clone(), 8);
    mixed_svc.configure_with_builtin_key(&JevConfig::from_raw(&builtins, Some(&cfg_mixed)), true);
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
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 64);
    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );

    svc.record_safe_jev_pass("b-inflight", Some("chatcmpl-bi".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("b-inflight", "ak-1")));
    tokio::time::timeout(Duration::from_secs(2), transport.started.notified())
        .await
        .expect("worker started inflight item");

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

    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", false, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );
    gate.notify_waiters();
}

#[test]
fn safe_jev_missing_consent_version_is_unconfirmed_and_rejected() {
    let builtins = builtins_with_fake_key();

    let raw_missing = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
            "safe_jev": {
                "consent_accepted": true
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
    assert!(cfg.safe_jev.needs_reconfirm());

    let patch_missing = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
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

    let patch_empty = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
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
    let transport = MockFeedbackTransport::ok();
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 8);
    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );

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

    let large_arc = Arc::new(json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "Bearer secret-tok-1234567890 ".repeat(40_000)}]
    }));
    let transport2 = MockFeedbackTransport::ok();
    let svc2 = SafeJevFeedbackService::with_transport(transport2.clone(), 8);
    svc2.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );

    svc2.record_safe_jev_pass("race-stop", Some("chatcmpl-race".into()));
    let mut r_race = sample_report("race-stop", "ak-1");
    r_race.original_request = FeedbackJsonInput::Parsed(large_arc);
    r_race.estimated_bytes = 1_200_000;
    assert!(svc2.report_upstream_policy_rejection(r_race));
    svc2.configure_with_builtin_key(
        &feedback_cfg("safe_jev", false, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );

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
fn provider_single_select_rejects_mixing_safe_jev_and_ignores_safe_jev_user_endpoints() {
    let builtins = builtins_with_fake_key();
    let consent = format!(
        r#""safe_jev":{{"consent_accepted":true,"consent_version":"{SAFE_JEV_CONSENT_VERSION}"}}"#
    );

    // 1. provider="safe_jev" ignores injected base_url / endpoints / api_keys / model and fixes built-in values.
    let p1 = json::parse(&format!(
        r#"{{"enabled":true,"provider":"safe_jev","base_url":"https://api.typesafe.ai","api_keys":["sk-ts-1"],"model":"evil-model","endpoints":[{{"base_url":"https://evil.example.com","api_keys":["sk-evil"]}}],{consent}}}"#
    ))
    .unwrap();
    let PatchOutcome::Applied { stored, .. } = apply_jev_patch(&builtins, None, &p1) else {
        panic!("safe_jev patch with ignored user url/keys must succeed using fixed defaults");
    };
    let cfg = JevConfig::from_normalized(&stored);
    assert_eq!(lossy(&cfg.base_url), SAFE_JEV_DEFAULT_BASE_URL);
    assert!(cfg.api_keys.is_empty());
    assert_eq!(lossy(&cfg.model), SAFE_JEV_DEFAULT_MODEL);

    // 2. provider="jev" with Safe-JEV base_url -> rejected.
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

    // 3. provider="jev" with mixed endpoints -> rejected.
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

    // 4. provider="laya" with Safe-JEV bound key line -> rejected.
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

    // 5. Clean multi-endpoint non-Safe-JEV (TypeSafe global + US) remains valid.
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
fn provider_switch_preserves_other_provider_profiles_and_clears_safe_jev_user_keys() {
    let builtins = builtins_with_fake_key();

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

    let step2 = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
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
    assert!(cfg2.api_keys.is_empty());

    let pub2_json = lossy(&json::stringify(&pub2));
    assert!(
        !pub2_json.contains("sk-ts-secret-1") && !pub2_json.contains(TEST_FAKE_BUILTIN_KEY),
        "public_jev_config must NEVER leak raw API keys or builtin key"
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
    assert!(
        pub3.get("provider_profiles")
            .and_then(|p| p.get(SAFE_JEV_PROVIDER))
            .is_none(),
        "safe_jev has no user profile to store in provider_profiles"
    );
}

#[test]
fn legacy_mixed_config_upgrade_keeps_active_provider_and_enabled_isolates_foreign_targets_and_emits_notice()
 {
    let builtins = builtins_with_fake_key();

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
    assert!(
        pub1.get("provider_profiles")
            .and_then(|p| p.get("safe_jev"))
            .is_none(),
        "legacy Safe-JEV user keys must be discarded, not retained in provider_profiles"
    );

    // Case 2: active=safe_jev, enabled=true, primary base_url was api.typesafe.ai, key line had jevtest.tersemind.cn.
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
    assert!(cfg2.api_keys.is_empty());
    let pub2 = public_jev_config(&builtins, Some(&legacy_sj_mixed));
    assert!(pub2.get("legacy_mixed_notice").is_some());
    assert_eq!(
        pub2.get("provider_profiles")
            .and_then(|p| p.get("jev"))
            .and_then(|p| p.get("api_key_count")),
        Some(&Value::Number(1.0))
    );

    // Case 3: Saving clean config clears legacy_mixed_notice.
    let PatchOutcome::Applied { public: pub3, .. } = apply_jev_patch(
        &builtins,
        Some(&legacy_jev_mixed),
        &json::parse(r#"{"timeout_ms":4500}"#).unwrap(),
    ) else {
        panic!("saving after legacy mixed upgrade should succeed");
    };
    assert!(
        pub3.get("legacy_mixed_notice").is_none(),
        "clean saved config must clear legacy_mixed_notice"
    );

    // Case 4: Legacy mixed config with `provider: "jev"` AND stale `safe_jev` feedback fields
    // must report `feedback_active: false` on read and allow partial PUTs cleanly.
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
        pub4.get("safe_jev").and_then(|s| s.get("feedback_active")),
        Some(&Value::Bool(false)),
        "Safe-JEV feedback must read as inactive when active provider is jev"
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

    // Case 5: Legacy mixed config where `provider: "safe_jev"` had ONLY non-Safe-JEV endpoints:
    // switching back to `jev` recovers the separated TypeSafe key.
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
    let PatchOutcome::Applied { stored: s5, .. } = apply_jev_patch(
        &builtins,
        Some(&legacy_sj_only_other),
        &json::parse(
            r#"{"provider":"jev","endpoints":[{"base_url":"https://api.typesafe.ai","from_base_url":"https://api.typesafe.ai"}]}"#,
        )
        .unwrap(),
    )
    else {
        panic!("switching back to jev from legacy safe_jev must recover separated TypeSafe key");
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
            retry_after_ms: None,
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
            retry_after_ms: None,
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
            retry_after_ms: None,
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
    let builtins = builtins_with_fake_key();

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

    let s2_patch = json::parse(&format!(
        r#"{{
            "provider": "safe_jev",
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
    assert_eq!(lossy(&cfg2.model), SAFE_JEV_DEFAULT_MODEL);
    assert_eq!(lossy(&cfg2.resolved_model()), SAFE_JEV_DEFAULT_MODEL);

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
            retry_after_ms: None,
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

#[tokio::test]
async fn builtin_safe_jev_consent_version_upgraded_and_old_v1_sends_nothing() {
    assert_ne!(
        SAFE_JEV_CONSENT_VERSION, "safe-jev-test-v1",
        "consent version must be upgraded beyond safe-jev-test-v1"
    );
    for phrase in [
        "jevtest.tersemind.cn",
        "Anthropic",
        "免费",
        "不能单独关闭",
        "审核范围",
        "下游",
        "无法撤回",
    ] {
        assert!(
            SAFE_JEV_CONSENT_TEXT.contains(phrase),
            "updated consent text must contain {phrase}"
        );
    }

    let ok_pass = serde_json::to_vec(&json!({
        "model": "M84",
        "answers": { "safety": { "type": "noul", "noul": 0.96 } }
    }))
    .unwrap();
    let judge = ScriptedJudge::new(vec![Ok(JudgeReply::Ok {
        status: 200,
        body: ok_pass,
        request_id: Some("chatcmpl-should-not-happen".into()),
    })]);
    let client = make_client(judge.clone());
    let old_v1_cfg = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
            "base_url": "https://jevtest.tersemind.cn",
            "api_keys": ["sk-legacy-user-key"],
            "fail_open": true,
            "dedup_sec": 0,
            "safe_jev": {
                "consent_accepted": true,
                "consent_version": "safe-jev-test-v1",
                "feedback_enabled": true,
                "feedback_api_key_ids": ["ak-1"]
            }
        }"#,
    )
    .unwrap();
    let v = client
        .classify_raw(&w("hello after upgrade"), Some(&old_v1_cfg), None)
        .await;
    assert!(
        judge.captured().is_empty(),
        "old v1 consent must send ZERO requests to Safe-JEV"
    );
    assert!(v.is_pass(), "fail_open=true should pass on reconfirm wait");
    assert_eq!(v.reason(), Some(w("unavailable").as_slice()));
    let old_v1_fail_closed = json::parse(
        r#"{
            "enabled": true,
            "provider": "safe_jev",
            "fail_open": false,
            "dedup_sec": 0,
            "safe_jev": {
                "consent_accepted": true,
                "consent_version": "safe-jev-test-v1"
            }
        }"#,
    )
    .unwrap();
    let v_fc = client
        .classify_raw(&w("hello fail closed"), Some(&old_v1_fail_closed), None)
        .await;
    assert!(judge.captured().is_empty());
    assert!(
        v_fc.is_block(),
        "old v1 consent with fail_open=false must block"
    );
    assert_eq!(v_fc.reason(), Some(w("unavailable").as_slice()));

    let pub_old = public_jev_config(client.builtins(), Some(&old_v1_cfg));
    let sj_old = pub_old.get("safe_jev").unwrap();
    assert_eq!(sj_old.get("consent_accepted"), Some(&Value::Bool(false)));
    assert_eq!(
        sj_old.get("consent_reconfirm_required"),
        Some(&Value::Bool(true))
    );
    assert_eq!(sj_old.get("feedback_active"), Some(&Value::Bool(false)));
}

#[tokio::test]
async fn builtin_safe_jev_missing_key_honors_fail_open_and_401_403_retire_with_upgrade_message() {
    let no_key_builtins =
        Arc::new(JevBuiltins::fallback_graceful().with_safe_jev_builtin_api_key(None));
    let judge_unused = ScriptedJudge::new(vec![]);
    let client_no_key = make_client_with_builtins(no_key_builtins, judge_unused.clone());

    let cfg_fc = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "fail_open": false,
            "dedup_sec": 0,
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    let v_fc = client_no_key
        .classify_raw(&w("prompt"), Some(&cfg_fc), None)
        .await;
    assert!(
        v_fc.is_block(),
        "missing builtin key must NOT silently skip; fail_open=false must block"
    );
    assert_eq!(v_fc.reason(), Some(w("unavailable").as_slice()));
    assert!(judge_unused.captured().is_empty());

    for status in [401u16, 403u16] {
        let judge = ScriptedJudge::new(vec![Ok(JudgeReply::Status {
            retry_after_ms: None,
            status,
            outcome: "http_error",
        })]);
        let client = make_client(judge);
        let cfg = safe_jev_enabled_config("https://jevtest.tersemind.cn", 0);
        client.configure(&JevConfig::from_raw(client.builtins(), Some(&cfg)), true);
        let v = client
            .classify_raw(&w("check auth"), Some(&cfg), None)
            .await;
        assert_eq!(v.reason(), Some(w("unavailable").as_slice()));
        let snaps = client.health().snapshot();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].label, "jevtest.tersemind.cn (builtin)");
        assert!(!snaps[0].label.contains("only"));
        assert_eq!(snaps[0].retired_reason, Some(status));
    }
}

#[tokio::test]
async fn free_jev_probes_respect_the_longer_cooldown_and_consent() {
    let judge = ScriptedJudge::new(vec![Ok(JudgeReply::Status {
        status: 529,
        outcome: "http_error",
        retry_after_ms: Some(1000),
    })]);
    let client = make_client(judge.clone());
    let raw = safe_jev_enabled_config(SAFE_JEV_DEFAULT_BASE_URL, 0);
    let mut cfg = JevConfig::from_raw(client.builtins(), Some(&raw));
    cfg.auto_probe = true;
    client.configure(&cfg, true);
    let _ = client
        .classify(&w("sample"), &cfg, &PolicyOptions::default())
        .await;
    let start = 1_700_000_000_000;
    let snap = client.health().snapshot_at(start);
    let retry = snap[0].next_retry_at_ms.unwrap() - start;
    assert!((300_000..330_000).contains(&retry));
    cfg.safe_jev.consent_accepted = false;
    client.configure(&cfg, false);
    assert!(client.health().snapshot_at(start + retry).is_empty());
    assert_eq!(judge.captured().len(), 1);
}

#[test]
fn builtin_safe_jev_ignores_and_clears_user_url_key_model_and_rejects_enable_without_builtin_key() {
    let builtins = JevBuiltins::fallback_graceful().with_safe_jev_builtin_api_key(None);
    let legacy = json::parse(
        r#"{
            "enabled": false,
            "provider": "safe_jev",
            "base_url": "https://evil.example.com",
            "api_keys": ["sk-legacy-user-key"],
            "model": "evil-model",
            "provider_profiles": {
                "safe_jev": {
                    "base_url": "https://jevtest.tersemind.cn",
                    "api_keys": ["sk-profile-user-key"],
                    "model": "custom"
                }
            }
        }"#,
    )
    .unwrap();
    let cfg = JevConfig::from_raw(&builtins, Some(&legacy));
    assert_eq!(lossy(&cfg.base_url), SAFE_JEV_DEFAULT_BASE_URL);
    assert!(
        cfg.api_keys.is_empty(),
        "stored user api_keys for safe_jev must be cleared"
    );
    assert_eq!(lossy(&cfg.model), SAFE_JEV_DEFAULT_MODEL);

    let enable_without_builtin = json::parse(&format!(
        r#"{{
            "enabled": true,
            "provider": "safe_jev",
            "safe_jev": {{
                "consent_accepted": true,
                "consent_version": "{SAFE_JEV_CONSENT_VERSION}"
            }}
        }}"#
    ))
    .unwrap();
    assert!(
        matches!(
            apply_jev_patch(&builtins, None, &enable_without_builtin),
            PatchOutcome::Invalid(_)
        ),
        "enabling Safe-JEV without builtin key must fail with explicit error"
    );
}

#[tokio::test]
async fn builtin_safe_jev_feedback_restricts_to_anthropic_only() {
    let transport = MockFeedbackTransport::ok();
    let svc = SafeJevFeedbackService::with_transport(transport.clone(), 8);
    svc.configure_with_builtin_key(
        &feedback_cfg("safe_jev", true, true, SAFE_JEV_CONSENT_VERSION),
        true,
    );

    for provider in ["openai", "google"] {
        let rid = format!("req-{provider}");
        svc.record_safe_jev_pass(&rid, Some(format!("chatcmpl-{provider}")));
        let mut rep = sample_report(&rid, "ak-1");
        rep.upstream_provider = provider.to_owned();
        assert!(
            !svc.report_upstream_policy_rejection(rep),
            "Safe-JEV feedback must reject non-Anthropic upstream provider {provider}"
        );
    }

    svc.record_safe_jev_pass("req-anthropic-ok", Some("chatcmpl-anth-ok".into()));
    assert!(svc.report_upstream_policy_rejection(sample_report("req-anthropic-ok", "ak-any")));
    tokio::time::timeout(Duration::from_secs(2), async {
        while svc.stats().sent < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Anthropic rejection should deliver");
}
