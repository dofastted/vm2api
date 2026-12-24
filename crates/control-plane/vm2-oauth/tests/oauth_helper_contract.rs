//! The contract with `kin-oauth-auth`: what the control plane sends on stdin, and which answers it
//! accepts. The helper ships as a pinned binary, so a fake executable stands in for it here.
#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use vm2_oauth::contract::REDIRECT_URI;
use vm2_oauth::oauth_auth::{
    exchange_code_payload, guest_result, native_result, run_native, session_key_payload,
};
use vm2_oauth::process::Captured;

/// A helper that records its stdin and prints `answer` as its last line.
struct FakeHelper {
    dir: PathBuf,
}

impl FakeHelper {
    fn new(answer: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let dir = std::env::temp_dir().join(format!(
            "vm2api-oauth-helper-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create helper dir");
        fs::write(dir.join("answer"), format!("starting\n{answer}\n")).expect("write answer");
        let helper = Self { dir };
        fs::write(
            helper.bin(),
            "#!/bin/sh\ncat > \"$(dirname \"$0\")/stdin\"\ncat \"$(dirname \"$0\")/answer\"\n",
        )
        .expect("write helper");
        fs::set_permissions(helper.bin(), fs::Permissions::from_mode(0o755)).expect("chmod");
        helper
    }

    fn bin(&self) -> PathBuf {
        self.dir.join("kin-oauth-auth")
    }

    fn received(&self) -> Value {
        let stdin = fs::read_to_string(self.dir.join("stdin")).expect("helper stdin");
        serde_json::from_str(stdin.trim()).expect("one JSON object on stdin")
    }
}

impl Drop for FakeHelper {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn code_exchange_sends_the_parsed_code_and_returns_the_credential() {
    let helper = FakeHelper::new(
        r#"{"ok":true,"credential":{"access_token":"fixture-access","refresh_token":"fixture-refresh"}}"#,
    );
    // The operator pastes the whole callback URL.
    let pasted = format!("{REDIRECT_URI}?code=the-code&state=the-state");
    let payload = exchange_code_payload(&pasted, "verifier", "", None, "setup-token", 5000);

    let credential = run_native(&helper.bin(), &payload, "socks5h://127.0.0.1:1", None)
        .await
        .expect("credential");

    assert_eq!(credential["refresh_token"], "fixture-refresh");
    assert_eq!(
        helper.received(),
        json!({
            "operation": "exchange_code",
            "code": "the-code",
            "state": "the-state",
            "code_verifier": "verifier",
            "redirect_uri": REDIRECT_URI,
            "runtime_mode": "setup-token",
            "timeout_ms": 5000,
            "proxy_url": "socks5h://127.0.0.1:1",
        })
    );
}

#[tokio::test]
async fn session_key_import_reports_the_helpers_own_error_code() {
    let helper = FakeHelper::new(
        r#"{"ok":false,"error":{"code":"session_stale","message":"Session is not fresh enough"}}"#,
    );
    let payload =
        session_key_payload(" 'sk-ant-sid-fixture' ", false, None, 5000).expect("payload");

    let error = run_native(&helper.bin(), &payload, "", None)
        .await
        .expect_err("refused");

    assert_eq!(error.code, "session_stale");
    assert_eq!(error.message, "Session is not fresh enough");
    let sent = helper.received();
    assert_eq!(sent["operation"], "session_key");
    assert_eq!(sent["session_key"], "sk-ant-sid-fixture");
    assert_eq!(sent["runtime_mode"], "oauth");
}

#[test]
fn a_session_key_of_the_wrong_kind_never_reaches_the_helper_or_the_message() {
    let secret = "sk-ant-api03-0123456789abcdefghijklmnopqrstuvwxyz";
    let error = session_key_payload(secret, false, None, 5000).expect_err("rejected");
    assert_eq!(error.code, "cookie_auth_failed");
    assert!(!error.message.contains(secret), "{}", error.message);
}

fn answer(code: Option<i32>, stdout: &str) -> Captured {
    Captured {
        code,
        stdout: stdout.to_string(),
        stderr: String::new(),
        timed_out: false,
        output_limit: false,
        spawn_error: None,
    }
}

#[test]
fn an_answer_without_a_credential_is_never_a_login() {
    for stdout in [
        "",
        "not json",
        r#"{"ok":true}"#,
        r#"{"ok":true,"credential":{}}"#,
    ] {
        assert_eq!(
            native_result(&answer(Some(0), stdout))
                .expect_err(stdout)
                .code,
            "oauth_auth_output_invalid",
            "controller: {stdout}"
        );
        assert_eq!(
            guest_result(&answer(Some(0), stdout))
                .expect_err(stdout)
                .code,
            "oauth_auth_output_invalid",
            "guest: {stdout}"
        );
    }
    // Inside a slot the exit status counts too.
    let credential = r#"{"ok":true,"credential":{"access_token":"fixture-access"}}"#;
    assert!(guest_result(&answer(Some(0), credential)).is_ok());
    assert!(guest_result(&answer(Some(1), credential)).is_err());
}
