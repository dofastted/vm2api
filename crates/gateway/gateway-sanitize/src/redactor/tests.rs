use super::*;
use gateway_ir::{
    FlatBlock, FlatItem, NormalizedFlatRequest, RoutingFacts, TargetChannel, WireProtocol,
};
use std::sync::Arc;

fn enabled_ctx() -> SlotContext {
    let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
    ctx.redaction_enabled = true;
    ctx
}

#[test]
fn fail_closed_blocks_invalid_custom_regex_and_oversized_slices() {
    let bad = NativeRedactor::new(RedactorConfig {
        custom_rules: vec![CustomRedactionRule {
            label: "BAD".to_owned(),
            mode: CustomRedactionMode::Regex,
            pattern: "[unclosed(".to_owned(),
            case_insensitive: false,
        }],
        ..RedactorConfig::default()
    });

    let req = Arc::new(NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::Anthropic,
        "gemini-2.5-pro",
        true,
    )));
    let mut draft = AttemptDraft::from_shared(req);
    let err = bad.sanitize(&mut draft, &enabled_ctx()).unwrap_err();
    assert!(matches!(err, SanitizeError::RedactionFailedClosed(_)));

    // Empty-matching regex MUST also fail closed
    let empty_re = NativeRedactor::new(RedactorConfig {
        custom_rules: vec![CustomRedactionRule {
            label: "EMPTY".to_owned(),
            mode: CustomRedactionMode::Regex,
            pattern: "a*".to_owned(),
            case_insensitive: false,
        }],
        ..RedactorConfig::default()
    });
    let mut draft2 = AttemptDraft::from_shared(Arc::new(NormalizedFlatRequest::new(
        RoutingFacts::new(WireProtocol::Anthropic, "gemini-2.5-pro", true),
    )));
    assert!(matches!(
        empty_re.sanitize(&mut draft2, &enabled_ctx()).unwrap_err(),
        SanitizeError::RedactionFailedClosed(_)
    ));
}

#[test]
fn builtin_detectors_mask_secrets_and_pii_while_sparing_false_positives() {
    let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
        WireProtocol::OpenAiChat,
        "gemini-2.5-pro",
        true,
    ));
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    // Valid ISO 7064 mod-11 CN ID: 11010519491231002X; Valid Luhn Visa: 4532015112830366
    req.items.push(FlatItem::user_text(
        0,
        format!(
            concat!(
                "Email: alice.dev@corp.io, Phone: +86-13800138000, ",
                "ID: 11010519491231002X, Card: 4532-0151-1283-0366, ",
                "Auth: Bearer super_secret_token_987654, Key: sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12, ",
                "JWT: {jwt}\n",
                "Keep safe: git@github.com:org/repo, icon@2x.png, user@example.com, ",
                "UUID: 550e8400-e29b-41d4-a716-446655440000, pi=3.13800138000"
            ),
            jwt = jwt
        ),
    ));
    req.after_parse();

    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let redactor = NativeRedactor::default_configured();
    redactor.sanitize(&mut draft, &enabled_ctx()).unwrap();

    let FlatBlock::Text { text: masked, .. } = &draft.items()[0].block else {
        panic!("expected text");
    };

    assert!(masked.starts_with("Email: [[KIN_REDACT_0001]], Phone: [[KIN_REDACT_0002]]"));
    assert!(!masked.contains("alice.dev@corp.io"));
    assert!(!masked.contains("13800138000\n"));
    assert!(!masked.contains("+86-13800138000"));
    assert!(!masked.contains("11010519491231002X"));
    assert!(!masked.contains("4532-0151-1283-0366"));
    assert!(!masked.contains("super_secret_token_987654"));
    assert!(masked.contains("Auth: Bearer [[KIN_REDACT_"));
    assert!(!masked.contains("sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"));
    assert!(!masked.contains(jwt));

    // False-positive guards preserved verbatim
    assert!(masked.contains("git@github.com:org/repo"));
    assert!(masked.contains("icon@2x.png"));
    assert!(masked.contains("user@example.com"));
    assert!(masked.contains("550e8400-e29b-41d4-a716-446655440000"));
    assert!(masked.contains("pi=3.13800138000"));

    // Round-trip unmask restores 100% of original secrets!
    let restored = draft.id_map.unmask_redacted_text(masked);
    assert!(restored.contains("alice.dev@corp.io"));
    assert!(restored.contains("+86-13800138000"));
    assert!(restored.contains("11010519491231002X"));
    assert!(restored.contains("4532-0151-1283-0366"));
    assert!(restored.contains("Bearer super_secret_token_987654"));
    assert!(restored.contains("sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"));
    assert!(restored.contains(jwt));
}

#[test]
fn p2_json_value_redaction_roundtrip_and_fail_closed() {
    let mut id_map = AttemptIdMap::new();
    let mut val = serde_json::json!({
        "query": "Contact alice@secret-corp.io about sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12",
        "nested": ["Bearer topsecret_token_value_12345"]
    });
    assert!(matches!(
        NativeRedactor::unconfigured()
            .redact_json_value(&mut val, &mut id_map)
            .unwrap_err(),
        SanitizeError::RedactionFailedClosed(_)
    ));
    let redactor = NativeRedactor::default_configured();
    redactor.redact_json_value(&mut val, &mut id_map).unwrap();
    let s = serde_json::to_string(&val).unwrap();
    assert!(!s.contains("alice@secret-corp.io"));
    assert!(!s.contains("sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"));
    assert!(!s.contains("topsecret_token_value_12345"));
    assert!(s.contains("[[KIN_REDACT_"));

    NativeRedactor::restore_json_value(&mut val, &id_map);
    assert_eq!(
        val["query"],
        "Contact alice@secret-corp.io about sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"
    );
    assert_eq!(val["nested"][0], "Bearer topsecret_token_value_12345");

    let redactor = NativeRedactor::new(RedactorConfig {
        words: vec!["Public".into()],
        allow: vec!["PUBLIC".into()],
        ..Default::default()
    });
    let args = r#"{ "value" : "Public" }"#;
    let mut counter = 1;
    let masked = redactor.mask_json_args_slice(args, &mut id_map, &mut counter);
    assert_eq!(masked, args);
}

#[test]
fn would_redact_fails_closed_like_sanitize() {
    // Review 2.2: uninitialized, misconfigured, or oversized — all `true`, the text stays.
    let unconfigured = NativeRedactor::unconfigured();
    assert!(unconfigured.would_redact("普通中文"));
    let broken = NativeRedactor::new(RedactorConfig {
        custom_rules: vec![CustomRedactionRule {
            label: "BAD".to_owned(),
            mode: CustomRedactionMode::Regex,
            pattern: "[unclosed(".to_owned(),
            case_insensitive: false,
        }],
        ..RedactorConfig::default()
    });
    assert!(broken.would_redact("普通中文"));
    let small = NativeRedactor::new(RedactorConfig {
        max_slice_bytes: 8,
        ..RedactorConfig::default()
    });
    assert!(small.would_redact("超过八个字节的普通中文文本"));
    // 8 bytes: exactly at the limit, and nothing to mask in it.
    assert!(!small.would_redact("12345678"));
    // A configured redactor with no detectors at all masks nothing.
    let empty = NativeRedactor::new(RedactorConfig {
        secrets: false,
        personal: false,
        ..RedactorConfig::default()
    });
    assert!(!empty.would_redact("普通中文"));
}

#[test]
fn would_redact_mirrors_sanitize_hits_and_ignores_allowlist_and_placeholders() {
    let redactor = NativeRedactor::new(RedactorConfig {
        allowlist: vec!["AKIAIOSFODNN7EXAMPLE".to_owned()],
        ..RedactorConfig::default()
    });
    // Built-in secret detector (same shapes `sanitize` masks).
    assert!(redactor.would_redact("混合中文 Key: sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12 请翻译"));
    assert!(redactor.would_redact("Email: alice.dev@corp.io, Phone: +86-13800138000"));
    // Allowlisted text is not sensitive here, exactly as in `sanitize`; the same shape
    // without the allowlist entry is.
    assert!(!redactor.would_redact("AKIAIOSFODNN7EXAMPLE is allowed"));
    let strict = NativeRedactor::default_configured();
    assert!(strict.would_redact("AKIAIOSFODNN7EXAMPLE is not allowed"));
    // Existing placeholders are not re-flagged.
    assert!(!redactor.would_redact("已脱敏 [[KIN_REDACT_0001]] 之后"));
    // Plain text: nothing to mask.
    assert!(!redactor.would_redact("普通中文文本 nothing special"));
    assert!(!redactor.would_redact(""));
}
