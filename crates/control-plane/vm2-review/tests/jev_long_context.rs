use std::sync::Arc;

use vm2_jscompat::json::{self, Value};
use vm2_jscompat::string::{lossy, w};
use vm2_review::document::{V2Options, jev_model_document, policy_document_v2};
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, SystemClock, jev_targets};
use vm2_review::jev::config::{JevConfig, PatchOutcome, apply_jev_patch, validate_jev_patch};
use vm2_review::jev::http::{
    JudgeFuture, JudgeReply, JudgeRequest, JudgeTransport, MAX_TOKENS_EXCEEDED, http_error_outcome,
    is_typesafe_systemone,
};
use vm2_review::jev::usage::MemoryUsageSink;

#[test]
fn opt_in_round_trips_and_partial_updates_keep_the_larger_budget() {
    let builtins = JevBuiltins::fallback_graceful();
    let legacy = JevConfig::from_raw(&builtins, None);
    assert!(!legacy.typesafe_long_context);
    assert_eq!((legacy.max_state_chars, legacy.timeout_ms), (16_000, 4_000));
    let large = json::parse(r#"{"max_state_chars":120000,"timeout_ms":15000}"#).unwrap();
    assert_eq!(validate_jev_patch(&builtins, &large).len(), 2);
    for invalid in [
        r#"{"typesafe_long_context":"true"}"#,
        r#"{"typesafe_long_context":true,"timeout_ms":30001}"#,
        r#"{"typesafe_long_context":true,"base_url":"https://api.typesafe.ai","max_state_chars":200001}"#,
        r#"{"typesafe_long_context":true,"provider":"laya","max_state_chars":120000}"#,
    ] {
        assert!(!validate_jev_patch(&builtins, &json::parse(invalid).unwrap()).is_empty());
    }
    let enable = json::parse(r#"{"base_url":"https://api.typesafe.ai","typesafe_long_context":true,"model":"jev-1.16.0"}"#).unwrap();
    let PatchOutcome::Applied { stored, public, .. } = apply_jev_patch(&builtins, None, &enable)
    else {
        panic!("expected an opt-in")
    };
    assert_eq!(
        public.get("typesafe_long_context"),
        Some(&Value::Bool(true))
    );
    let PatchOutcome::Applied { stored, .. } = apply_jev_patch(&builtins, Some(&stored), &large)
    else {
        panic!("expected a partial update")
    };
    let cfg = JevConfig::from_normalized(&stored);
    assert!(cfg.typesafe_long_context);
    assert_eq!(lossy(&cfg.resolved_model()), "jev-1.16.0");
    assert_eq!((cfg.max_state_chars, cfg.timeout_ms), (120_000, 15_000));
    let disable = json::parse(r#"{"typesafe_long_context":false}"#).unwrap();
    let PatchOutcome::Applied { stored, .. } = apply_jev_patch(&builtins, Some(&stored), &disable)
    else {
        panic!("expected a partial opt-out")
    };
    let cfg = JevConfig::from_normalized(&stored);
    assert!(!cfg.typesafe_long_context);
    assert_eq!((cfg.max_state_chars, cfg.timeout_ms), (64_000, 8_000));
}

#[test]
fn every_effective_destination_must_be_official_including_partial_updates() {
    let builtins = JevBuiltins::fallback_graceful();
    let official = json::parse(
        r#"{
        "base_url":"https://api.typesafe.ai","api_keys":["a","https://api.us.typesafe.ai/v1 b"],
        "typesafe_long_context":true,"max_state_chars":180000,"timeout_ms":15000
    }"#,
    )
    .unwrap();
    assert!(JevConfig::from_raw(&builtins, Some(&official)).typesafe_long_context);
    for patch in [
        r#"{"base_url":"https://judge.example.org"}"#,
        r#"{"api_key":"https://judge.example.org key"}"#,
        r#"{"api_keys":["a","https://judge.example.org key"]}"#,
        r#"{"api_keys":["https://judge.example.org"]}"#,
        r#"{"endpoints":[{"base_url":"https://api.typesafe.ai"},{"base_url":"https://judge.example.org"}]}"#,
        r#"{"provider":"laya"}"#,
    ] {
        let change = json::parse(patch).unwrap();
        assert!(matches!(
            apply_jev_patch(&builtins, Some(&official), &change),
            PatchOutcome::Invalid(_)
        ));
    }
    let raw = json::parse(
        r#"{
        "base_url":"https://judge.example.org","typesafe_long_context":true,
        "max_state_chars":180000,"timeout_ms":15000
    }"#,
    )
    .unwrap();
    assert!(!validate_jev_patch(&builtins, &raw).is_empty());
    let cfg = JevConfig::from_raw(&builtins, Some(&raw));
    assert!(!cfg.typesafe_long_context);
    assert!(cfg.max_state_chars <= 64_000 && cfg.timeout_ms <= 8_000);
}

#[test]
fn mixed_case_url_schemes_use_the_same_destinations_for_long_context_and_review() {
    let builtins = JevBuiltins::fallback_graceful();
    for (line, official) in [
        ("HTTPS://b.example", false),
        ("HtTpS://b.example fake-key", false),
        ("HtTpS://api.us.typesafe.ai fake-key", true),
    ] {
        let raw = json::parse(&format!(
            r#"{{
            "base_url":"https://api.typesafe.ai", "api_keys":["a","{line}"],
            "typesafe_long_context":true, "max_state_chars":180000, "timeout_ms":15000
        }}"#
        ))
        .unwrap();
        let cfg = JevConfig::from_raw(&builtins, Some(&raw));
        let targets = jev_targets(&cfg.api_keys, &cfg.base_url);
        assert_eq!(targets.len(), 2);
        assert_eq!(is_typesafe_systemone(&lossy(&targets[1].url)), official);
        assert_eq!(
            matches!(
                apply_jev_patch(&builtins, None, &raw),
                PatchOutcome::Applied { .. }
            ),
            official
        );
        assert_eq!(cfg.typesafe_long_context, official);
        if !official {
            assert!(cfg.max_state_chars <= 64_000 && cfg.timeout_ms <= 8_000);
        }
    }
}

#[test]
fn only_official_systemone_endpoints_and_structured_limit_errors_match() {
    for host in ["api.typesafe.ai", "api.us.typesafe.ai"] {
        assert!(is_typesafe_systemone(&format!(
            "https://{host}/v1/systemone"
        )));
    }
    for url in [
        "https://api.typesafe.ai.example/v1/systemone",
        "https://api.typesafe.ai/v1/models",
        "http://api.typesafe.ai/v1/systemone",
        "https://api.typesafe.ai:8443/v1/systemone",
    ] {
        assert!(!is_typesafe_systemone(url));
    }
    let limit = br#"{"detail":{"code":"max_tokens_exceeded","message":"private input"}}"#;
    assert_eq!(http_error_outcome(400, limit), MAX_TOKENS_EXCEEDED);
    assert_eq!(http_error_outcome(429, limit), "http_error");
    for body in [
        br#"{"detail":{"message":"echo max_tokens_exceeded"}}"#.as_slice(),
        b"not JSON",
        &[b'x'; 8193],
    ] {
        assert_eq!(http_error_outcome(400, body), "http_error");
    }
}

fn client_with(transport: Arc<dyn JudgeTransport>) -> (JevClient, Arc<MemoryUsageSink>) {
    let usage = MemoryUsageSink::new();
    let client = JevClient::new(
        Arc::new(JevBuiltins::fallback_graceful()),
        transport,
        usage.clone(),
        FailureWatch::new(),
        Arc::new(SystemClock),
        ClientOptions::default(),
    );
    (client, usage)
}

struct ContextLimit;

impl JudgeTransport for ContextLimit {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        let payload: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(payload["model"], "jev-1.16.0");
        let state = payload["state"].as_str().unwrap();
        assert_eq!(
            state.encode_utf16().count() > 64_000,
            req.typesafe_long_context
        );
        assert_eq!(state.matches("tail-marker").count(), 1);
        Box::pin(async {
            Ok(JudgeReply::Status {
                retry_after_ms: None,
                status: 400,
                outcome: MAX_TOKENS_EXCEEDED,
            })
        })
    }
}

#[tokio::test]
async fn one_copy_of_the_current_turn_and_one_sanitized_usage_row() {
    let (client, usage) = client_with(Arc::new(ContextLimit));
    let request = serde_json::json!({"messages":[
        {"role":"user","content":"first turn"},
        {"role":"user","content":format!("{}tail-marker", "sample text. ".repeat(5500))}
    ]});
    let inbound = json::parse(&request.to_string()).unwrap();
    let source = Some(&inbound);
    let doc = policy_document_v2(source, source, V2Options::default());
    for text in [&doc, &jev_model_document(source, source)] {
        assert_eq!(lossy(text).matches("tail-marker").count(), 1);
    }
    let config = json::parse(
        r#"{
        "enabled":true,"base_url":"https://api.typesafe.ai","api_keys":["test-a","https://api.us.typesafe.ai test-b"],
        "model":"jev-1.16.0","typesafe_long_context":true,"max_state_chars":120000,
        "policy_review_scope":"bounded_context"
    }"#,
    )
    .unwrap();
    let verdict = client.classify_raw(&doc, Some(&config), None).await;
    assert_eq!(verdict.reason(), Some(w("review_incomplete").as_slice()));
    assert!(!verdict.is_pass());
    let rows = usage.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].http_status, Some(400));
    assert_eq!(rows[0].outcome, MAX_TOKENS_EXCEEDED);
}

#[tokio::test]
async fn token_limit_is_terminal_despite_fail_open_and_a_second_host() {
    let (client, usage) = client_with(Arc::new(ContextLimit));
    let state = w(&format!("{}tail-marker", "文".repeat(70_000)));
    for (long_context, fail_open) in [(true, true), (true, false), (false, true)] {
        let config = json::parse(&serde_json::json!({
            "enabled":true, "base_url":"https://api.typesafe.ai",
            "api_keys":["test-a","https://api.us.typesafe.ai/v1 test-b"],
            "typesafe_long_context":long_context, "max_state_chars":if long_context {120000} else {64000},
            "model":"jev-1.16.0", "fail_open":fail_open
        }).to_string()).unwrap();
        let verdict = client.classify_raw(&state, Some(&config), None).await;
        assert!(verdict.is_block(), "fail_open={fail_open}");
        assert_eq!(verdict.reason(), Some(w("review_incomplete").as_slice()));
        assert_eq!(usage.rows().len(), 1);
        usage.clear();
    }
}

#[tokio::test]
async fn long_context_cannot_silently_drop_the_head_of_an_oversized_document() {
    let (client, usage) = client_with(Arc::new(ContextLimit));
    let config = json::parse(
        r#"{
        "enabled":true,"base_url":"https://api.typesafe.ai","api_keys":["test"],
        "typesafe_long_context":true,"max_state_chars":200000,"fail_open":true
    }"#,
    )
    .unwrap();
    let state = vec!['文' as u16; 300_000];
    let verdict = client.classify_raw(&state, Some(&config), None).await;
    assert_eq!(verdict.reason(), Some(w("review_incomplete").as_slice()));
    assert!(verdict.is_block());
    assert!(usage.rows().is_empty());
}

#[derive(Default)]
struct Rotate(std::sync::Mutex<Vec<tokio::time::Instant>>);

impl JudgeTransport for Rotate {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        self.0.lock().unwrap().push(req.deadline);
        Box::pin(async {
            Ok(JudgeReply::Status {
                retry_after_ms: None,
                status: 429,
                outcome: "http_error",
            })
        })
    }
}

#[tokio::test]
async fn long_context_rotation_shares_one_absolute_deadline() {
    let transport = Arc::new(Rotate::default());
    let (client, _) = client_with(transport.clone());
    let config = json::parse(
        r#"{
        "enabled":true,"base_url":"https://api.typesafe.ai","api_keys":["a","b"],
        "typesafe_long_context":true,"timeout_ms":15000
    }"#,
    )
    .unwrap();
    client
        .classify_raw(&w("ordinary input"), Some(&config), None)
        .await;
    let deadlines = transport.0.lock().unwrap();
    assert_eq!(deadlines.len(), 2);
    assert_eq!(deadlines[0], deadlines[1]);
}
