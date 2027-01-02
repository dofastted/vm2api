use super::super::normalize_proxy_url;
use super::*;
use serde_json::json;

#[test]
fn parse_codex_import_tokens_supports_raw_text_data_and_paste_modes() {
    let at_only = parse_codex_import_tokens(&json!({
        "mode": "access_token",
        "raw": "  eyJ_at_first  \neyJ_at_ignored\n"
    }))
    .expect("AT paste");
    assert_eq!(at_only.access_token, "eyJ_at_first");
    assert!(at_only.refresh_token.is_empty());

    let rt_only = parse_codex_import_tokens(&json!({
        "mode": "refresh_token",
        "text": "\nrt-line-1\nrt-line-2"
    }))
    .expect("RT paste");
    assert!(rt_only.access_token.is_empty());
    assert_eq!(rt_only.refresh_token, "rt-line-1");

    let from_data = parse_codex_import_tokens(&json!({
        "data": serde_json::to_string(&json!({
            "id": "legacy@example.com",
            "tokens": {
                "access_token": "at-from-data",
                "refresh_token": "rt-from-data",
                "id_token": "id-from-data"
            }
        })).unwrap()
    }))
    .expect("data JSON");
    assert_eq!(from_data.access_token, "at-from-data");
    assert_eq!(from_data.refresh_token, "rt-from-data");
    assert_eq!(from_data.id_token, "id-from-data");
    assert_eq!(from_data.email.as_deref(), Some("legacy@example.com"));

    let cpr = parse_codex_import_tokens(&json!({
        "documents": [
            { "provider": "anthropic", "document": { "access_token": "sk-ant-oat01-ignore" } },
            { "provider": "openai", "document": { "credentials": { "accessToken": "at-cpr", "refreshToken": "rt-cpr" } } }
        ]
    }))
    .expect("CPR openai doc");
    assert_eq!(cpr.access_token, "at-cpr");
    assert_eq!(cpr.refresh_token, "rt-cpr");
}

#[test]
fn parse_codex_import_tokens_rejects_openai_api_key_and_claude_secrets() {
    let err_api = parse_codex_import_tokens(&json!({
        "OPENAI_API_KEY": "sk-proj-not-oauth"
    }))
    .unwrap_err();
    assert_eq!(err_api.status, 400);
    assert_eq!(err_api.code, "not_oauth_account");

    let err_api_raw = parse_codex_import_tokens(&json!({
        "raw": "{\"OPENAI_API_KEY\":\"sk-proj-raw\"}"
    }))
    .unwrap_err();
    assert_eq!(err_api_raw.status, 400);
    assert_eq!(err_api_raw.code, "not_oauth_account");

    let err_api_line = parse_codex_import_tokens(&json!({
        "mode": "access_token",
        "text": "OPENAI_API_KEY=sk-proj-line"
    }))
    .unwrap_err();
    assert_eq!(err_api_line.status, 400);
    assert_eq!(err_api_line.code, "not_oauth_account");

    let err_claude_paste = parse_codex_import_tokens(&json!({
        "mode": "access_token",
        "raw": "sk-ant-oat01-claude-secret"
    }))
    .unwrap_err();
    assert_eq!(err_claude_paste.status, 400);
    assert_eq!(err_claude_paste.code, "credential_kind_mismatch");

    let err_claude_json = parse_codex_import_tokens(&json!({
        "tokens": { "access_token": "sk-ant-api03-secret" }
    }))
    .unwrap_err();
    assert_eq!(err_claude_json.status, 400);
    assert_eq!(err_claude_json.code, "credential_kind_mismatch");

    let err_claude_sid = parse_codex_import_tokens(&json!({
        "session_key": "sk-ant-sid01-secret"
    }))
    .unwrap_err();
    assert_eq!(err_claude_sid.status, 400);
    assert_eq!(err_claude_sid.code, "credential_kind_mismatch");
}

#[test]
fn normalize_proxy_url_converts_socks5_case_insensitively() {
    assert_eq!(
        normalize_proxy_url(Some("socks5://1.2.3.4:1080")).as_deref(),
        Some("socks5h://1.2.3.4:1080")
    );
    assert_eq!(
        normalize_proxy_url(Some("SOCKS5://user:pass@1.2.3.4:1080")).as_deref(),
        Some("socks5h://user:pass@1.2.3.4:1080")
    );
    assert_eq!(
        normalize_proxy_url(Some("Socks5://1.2.3.4:1080")).as_deref(),
        Some("socks5h://1.2.3.4:1080")
    );
    assert_eq!(
        normalize_proxy_url(Some("http://1.2.3.4:8080")).as_deref(),
        Some("http://1.2.3.4:8080")
    );
    assert_eq!(normalize_proxy_url(Some("   ")), None);
}

#[test]
fn codex_cred_runtime_utf8_multibyte_does_not_panic() {
    assert_eq!(
        normalize_proxy_url(Some("a中文代理")).as_deref(),
        Some("a中文代理")
    );
    assert!(!looks_like_claude_secret("中文密钥测试"));
    assert!(looks_like_claude_secret("SK-ANT-api03-test"));
}
