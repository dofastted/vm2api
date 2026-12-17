use std::sync::Arc;

use vm2_jscompat::json::{self, Value};
use vm2_jscompat::string::{lossy, w};
use vm2_review::document::{V2Options, jev_model_document, policy_document_v2};
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{ClientOptions, JevClient, SystemClock};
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
        r#"{"typesafe_long_context":true,"max_state_chars":1048577}"#,
        r#"{"typesafe_long_context":true,"provider":"laya","max_state_chars":120000}"#,
    ] {
        assert!(!validate_jev_patch(&builtins, &json::parse(invalid).unwrap()).is_empty());
    }
    let enable = json::parse(r#"{"typesafe_long_context":true,"model":"jev-1.16.0"}"#).unwrap();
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

struct ContextLimit;

impl JudgeTransport for ContextLimit {
    fn send(&self, req: JudgeRequest) -> JudgeFuture<'_> {
        assert!(req.typesafe_long_context);
        let payload: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(payload["model"], "jev-1.16.0");
        let state = payload["state"].as_str().unwrap();
        assert!(state.len() > 64_000);
        assert_eq!(state.matches("tail-marker").count(), 1);
        Box::pin(async {
            Ok(JudgeReply::Status {
                status: 400,
                outcome: MAX_TOKENS_EXCEEDED,
            })
        })
    }
}

#[tokio::test]
async fn one_copy_of_the_current_turn_and_one_sanitized_usage_row() {
    let usage = MemoryUsageSink::new();
    let client = JevClient::new(
        Arc::new(JevBuiltins::fallback_graceful()),
        Arc::new(ContextLimit),
        usage.clone(),
        FailureWatch::new(),
        Arc::new(SystemClock),
        ClientOptions::default(),
    );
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
        "enabled":true,"base_url":"https://api.typesafe.ai","api_keys":["test-a","test-b"],
        "model":"jev-1.16.0","typesafe_long_context":true,"max_state_chars":120000,
        "policy_review_scope":"bounded_context"
    }"#,
    )
    .unwrap();
    let verdict = client.classify_raw(&doc, Some(&config), None).await;
    assert_eq!(
        verdict.detail(),
        Some(w("上游 400 (max_tokens_exceeded)").as_slice())
    );
    assert!(!verdict.is_pass());
    let rows = usage.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].http_status, Some(400));
    assert_eq!(rows[0].outcome, MAX_TOKENS_EXCEEDED);
}
