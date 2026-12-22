//! Login terminal (`login: true`) and the post-login onboarding gate, against a scripted host.
//!
//! Phase 1 (regression of the pure-Rust control plane): a `login: true` ticket for an
//! unauthorized OAuth environment is issued and carried to the session, `terminal-start` gets
//! `login: true` + `proxy_sha256`, and a `login_complete` reply ends in a `login` frame.
//! Phase 2: the onboarding driver runs init -> probe_models -> smoke_chat through the host,
//! releases the environment only at the end, keeps the credential on failure and resumes from the
//! failed step.

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use vm2_gemini_admin::collab::{ProxyPoolView, SchedulerView, TerminalTickets};
use vm2_gemini_admin::terminal::{InFrame, TargetResolver, TerminalBridge, TerminalSocket};
use vm2_gemini_admin::{GeminiPanel, GeminiPanelDeps, HostApi, PanelError, PanelRequest};

const ENV: &str = "gemini-aaaaaaaaaaaaaaaaaaaaaaaa";
const PROXY_URL: &str = "socks5h://user:proxy-secret@198.51.100.7:1080";

// ------------------------------------------------------------------ fakes

struct Pool;

impl ProxyPoolView for Pool {
    fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
        vec![json!({"id": "px-1", "enabled": true, "status": "ok"})]
    }
    fn with_auth(&self, id: &str) -> Option<Value> {
        (id == "px-1").then(|| json!({"url": PROXY_URL}))
    }
}

#[derive(Default)]
struct Sched {
    syncs: Mutex<Vec<String>>,
    cleared: Mutex<Vec<String>>,
}

#[async_trait]
impl SchedulerView for Sched {
    async fn sync_config_now(&self, reason: &str) {
        self.syncs.lock().push(reason.to_owned());
    }
    async fn credential_replaced(&self, env_id: &str) {
        self.cleared.lock().push(env_id.to_owned());
    }
}

type StepOutcome = (String, Result<Value, (String, Value)>);

/// A host that keeps one environment and an onboarding state machine like gemini-host.py.
struct FakeHost {
    io_started: tokio::sync::Notify,
    env: Mutex<Value>,
    calls: Mutex<Vec<(String, Value)>>,
    io: Mutex<VecDeque<Value>>,
    /// Per step: `Ok(summary)` or `Err((code, extra))`.
    outcomes: Mutex<VecDeque<StepOutcome>>,
}

impl FakeHost {
    fn new(env: Value) -> Arc<Self> {
        Arc::new(Self {
            io_started: tokio::sync::Notify::new(),
            env: Mutex::new(env),
            calls: Mutex::new(Vec::new()),
            io: Mutex::new(VecDeque::new()),
            outcomes: Mutex::new(VecDeque::new()),
        })
    }

    fn ops(&self) -> Vec<String> {
        self.calls.lock().iter().map(|(o, _)| o.clone()).collect()
    }

    fn payload_of(&self, op: &str) -> Vec<Value> {
        self.calls
            .lock()
            .iter()
            .filter(|(o, _)| o == op)
            .map(|(_, p)| p.clone())
            .collect()
    }

    fn onboarding(&self) -> Value {
        self.env.lock()["onboarding"].clone()
    }

    fn answer(&self) -> Value {
        let env = self.env.lock().clone();
        json!({"onboarding": env.get("onboarding").cloned().unwrap_or(Value::Null), "environment": env})
    }

    fn begin_onboarding(&self) {
        let mut env = self.env.lock();
        env["onboarding"] = json!({
            "status": "pending",
            "current_step": "init",
            "steps": {
                "token_exchange": {"status": "completed"},
                "init": {"status": "pending"},
                "probe_models": {"status": "pending"},
                "smoke_chat": {"status": "pending"},
            }
        });
    }

    fn check_proxy(payload: &Value) -> Result<(), PanelError> {
        let digest = vm2_gemini_admin::terminal::proxy_sha256(PROXY_URL);
        if payload["proxy_id"] != json!("px-1")
            || payload["proxy_url"] != json!(PROXY_URL)
            || payload["proxy_sha256"] != json!(digest)
        {
            return Err(PanelError::host("gemini_proxy_calibration_mismatch", 409));
        }
        Ok(())
    }
}

#[async_trait]
impl HostApi for FakeHost {
    async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
        self.calls.lock().push((op.to_owned(), payload.clone()));
        match op {
            "get" => Ok(self.env.lock().clone()),
            "terminal-start" => Ok(json!({"ok": true})),
            "terminal-stop" => Ok(json!({})),
            "terminal-io" => {
                self.io_started.notify_one();
                tokio::task::yield_now().await;
                Ok(self
                    .io
                    .lock()
                    .pop_front()
                    .unwrap_or_else(|| json!({"data": "", "closed": false})))
            }
            "onboarding-get" => Ok(self.answer()),
            "onboarding-reset" => {
                tokio::task::yield_now().await;
                Self::check_proxy(&payload)?;
                if self.env.lock()["profile"].is_null() {
                    return Err(PanelError::host("gemini_oauth_required", 409));
                }
                let from_failed = payload["from_failed"] != json!(false);
                let mut env = self.env.lock();
                let ob = &mut env["onboarding"];
                let steps = ["init", "probe_models", "smoke_chat"];
                let start = if from_failed {
                    steps
                        .iter()
                        .position(|s| ob["steps"][*s]["status"] != json!("completed"))
                        .unwrap_or(steps.len())
                } else {
                    0
                };
                // The real host preserves completed_at when there is no step to retry.
                if start == steps.len() {
                    drop(env);
                    return Ok(self.answer());
                }
                for s in &steps[start..] {
                    ob["steps"][*s] = json!({"status": "pending"});
                }
                ob["status"] = json!("pending");
                ob["current_step"] = json!(steps.get(start).copied());
                drop(env);
                Ok(self.answer())
            }
            "onboarding-step" => {
                Self::check_proxy(&payload)?;
                let step = payload["step"].as_str().unwrap_or("").to_owned();
                if self.onboarding()["current_step"] != json!(step) {
                    return Err(PanelError::host("gemini_environment_conflict", 409));
                }
                let next = {
                    let mut q = self.outcomes.lock();
                    let pos = q.iter().position(|(s, _)| *s == step);
                    pos.and_then(|p| q.remove(p)).map(|(_, r)| r)
                };
                let outcome = match (step.as_str(), payload.get("seat")) {
                    ("init", Some(seat)) if seat.get("error_code").is_some() => Err((
                        seat["error_code"].as_str().unwrap_or("").to_owned(),
                        json!({}),
                    )),
                    _ => next.unwrap_or_else(|| Ok(json!({}))),
                };
                let mut env = self.env.lock();
                let order = ["init", "probe_models", "smoke_chat"];
                let idx = order.iter().position(|s| *s == step).unwrap_or(0);
                match outcome {
                    Ok(summary) => {
                        let mut rec = json!({"status": "completed"});
                        if let (Some(r), Some(s)) = (rec.as_object_mut(), summary.as_object()) {
                            for (k, v) in s {
                                r.insert(k.clone(), v.clone());
                            }
                        }
                        env["onboarding"]["steps"][&step] = rec;
                        if step == "probe_models" {
                            env["models"] = json!(["gemini-3-flash", "gemini-3-pro"]);
                            env["models_discovered"] = json!(true);
                        }
                        if idx + 1 == order.len() {
                            env["onboarding"]["status"] = json!("completed");
                            env["onboarding"]["current_step"] = Value::Null;
                        } else {
                            env["onboarding"]["status"] = json!("pending");
                            env["onboarding"]["current_step"] = json!(order[idx + 1]);
                        }
                    }
                    Err((code, extra)) => {
                        let mut rec = json!({"status": "failed", "error_code": code});
                        if let (Some(r), Some(s)) = (rec.as_object_mut(), extra.as_object()) {
                            for (k, v) in s {
                                r.insert(k.clone(), v.clone());
                            }
                        }
                        env["onboarding"]["steps"][&step] = rec;
                        env["onboarding"]["status"] = json!("failed");
                    }
                }
                drop(env);
                Ok(self.answer())
            }
            other => Err(PanelError::host(&format!("unexpected_op:{other}"), 500)),
        }
    }
}

fn base_env(auth_state: &str) -> Value {
    json!({
        "id": ENV,
        "name": "g-01",
        "proxy_id": "px-1",
        "auth_state": auth_state,
        "auth_method": "oauth",
        "profile": "0123456789abcdef0123456789abcdef",
        "payload_mode": "legacy_release",
        "computer_profile": {"egress": {"request_ip_address": "198.51.100.7"}},
        "models": [],
        "account": {"state": "ok"},
    })
}

fn panel(host: Arc<FakeHost>, sched: Arc<Sched>) -> Arc<GeminiPanel> {
    let mut deps = GeminiPanelDeps::new(host, Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    deps.scheduler = sched;
    Arc::new(GeminiPanel::new(deps))
}

struct NoMaint;

#[async_trait]
impl vm2_gemini_admin::panel::MaintenanceApi for NoMaint {
    async fn call(
        &self,
        _op: vm2_gemini_admin::gemini_host::maintenance::MaintenanceOp,
        _body: Value,
    ) -> Result<Value, vm2_gemini_admin::gemini_host::GeminiError> {
        Ok(json!({}))
    }
}

/// A browser that sends nothing and records what the bridge sends.
#[derive(Default)]
struct Browser {
    disconnect: Option<Arc<FakeHost>>,
    frames: Vec<String>,
    binary: Vec<Vec<u8>>,
    closed: Option<u16>,
}

#[async_trait]
impl TerminalSocket for Browser {
    async fn recv(&mut self) -> Option<InFrame> {
        if let Some(host) = &self.disconnect {
            host.io_started.notified().await;
            return None;
        }
        std::future::pending().await
    }
    async fn send_text(&mut self, text: String) -> bool {
        self.frames.push(text);
        true
    }
    async fn send_binary(&mut self, data: Vec<u8>) -> bool {
        self.binary.push(data);
        true
    }
    async fn ping(&mut self) -> bool {
        true
    }
    async fn close(&mut self, code: u16) {
        self.closed = Some(code);
    }
}

fn bridge(panel: &Arc<GeminiPanel>, host: Arc<FakeHost>) -> Arc<TerminalBridge> {
    TerminalBridge::new(
        host,
        Arc::new(vm2_gemini_admin::terminal::PanelTargets(Arc::clone(panel))),
        Arc::new(|| 1_000),
    )
    .with_timing(Duration::from_millis(1), Duration::from_secs(60))
}

async fn wait_until(mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition not reached");
}

fn assert_no_secret(v: &Value) {
    let s = v.to_string();
    for needle in ["ya29.", "1//", "proxy-secret", "user:proxy", "code=4/"] {
        assert!(!s.contains(needle), "secret {needle} leaked in {s}");
    }
}

// ------------------------------------------------------------------ Phase 1

#[tokio::test]
async fn login_ticket_admits_unauthorized_oauth_environment() {
    let host = FakeHost::new(base_env("unverified"));
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let b = bridge(&p, host.clone());
    // A plain (non-login) terminal still requires an authorized environment.
    let err = b.issue_ticket(ENV, false).await.unwrap_err();
    assert_eq!(err.code(), "gemini_terminal_requires_oauth");
    assert_eq!(err.status(), Some(409));

    let ticket = b.issue_ticket(ENV, true).await.expect("login ticket");
    assert_eq!(ticket["login"], json!(true));
    let login = b
        .admit(ENV, ticket["ticket"].as_str().unwrap())
        .expect("admitted");
    assert!(login, "the ticket carries login: true to the session");
}

#[tokio::test]
async fn login_ticket_refuses_api_key_and_oauth_runtime_issue() {
    let mut env = base_env("unverified");
    env["auth_method"] = json!("api_key");
    let host = FakeHost::new(env);
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let err = bridge(&p, host).issue_ticket(ENV, true).await.unwrap_err();
    assert_eq!(err.code(), "gemini_terminal_requires_oauth");

    let mut env = base_env("unverified");
    env["oauth_runtime_issue"] = json!("gemini_sandbox_unavailable");
    let host = FakeHost::new(env);
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let err = bridge(&p, host).issue_ticket(ENV, true).await.unwrap_err();
    assert_eq!(err.code(), "gemini_sandbox_unavailable");
}

#[tokio::test]
async fn panel_route_reads_login_body_and_mints_login_ticket() {
    let host = FakeHost::new(base_env("reauth_required"));
    let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    let deferred: Arc<std::sync::OnceLock<Arc<GeminiPanel>>> = Arc::default();
    struct Late(Arc<std::sync::OnceLock<Arc<GeminiPanel>>>);
    #[async_trait]
    impl TargetResolver for Late {
        async fn resolve(
            &self,
            id: &str,
            login: bool,
        ) -> Result<serde_json::Map<String, Value>, PanelError> {
            vm2_gemini_admin::terminal::PanelTargets(Arc::clone(self.0.get().unwrap()))
                .resolve(id, login)
                .await
        }
    }
    let b = TerminalBridge::new(
        host.clone(),
        Arc::new(Late(deferred.clone())),
        Arc::new(|| 1),
    );
    deps.terminal = Some(b.clone() as Arc<dyn TerminalTickets>);
    let p = Arc::new(GeminiPanel::new(deps));
    let _ = deferred.set(p.clone());

    let path = format!("/api/panel/gemini/environments/{ENV}/terminal-ticket");
    let ans = p
        .handle(&PanelRequest::new("POST", &path).with_body(r#"{"login":true}"#))
        .await
        .unwrap();
    assert_eq!(ans.status, 200, "{:?}", ans.body);
    assert_eq!(ans.body.as_ref().unwrap()["data"]["login"], json!(true));

    // Without the body the old behaviour stays: a non-authorized environment is refused.
    let ans = p.handle(&PanelRequest::new("POST", &path)).await.unwrap();
    assert_eq!(ans.status, 409);
    assert_eq!(
        ans.body.as_ref().unwrap()["error"]["code"],
        json!("gemini_terminal_requires_oauth")
    );
}

#[tokio::test]
async fn login_session_passes_login_and_proxy_digest_then_sends_login_frame() {
    let host = FakeHost::new(base_env("unverified"));
    host.io
        .lock()
        .push_back(json!({"data": "", "closed": false}));
    let mut committed = base_env("authorized");
    committed["onboarding"] = json!({"status": "pending", "current_step": "init", "steps": {}});
    // No `closed` key: a login_complete reply is handled before the normal shape check.
    host.io.lock().push_back(json!({
        "data": "b2s=",
        "login_complete": true,
        "environment": committed,
    }));
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let b = bridge(&p, host.clone());
    b.set_on_login_complete(Some(p.login_complete_hook()));
    b.claim_session(ENV).unwrap();
    let mut ws = Browser::default();
    b.run_session(ENV, "cols=100&rows=30", true, &mut ws).await;

    let start = host
        .payload_of("terminal-start")
        .pop()
        .expect("terminal-start");
    assert_eq!(start["login"], json!(true));
    assert_eq!(
        start["proxy_sha256"],
        json!(vm2_gemini_admin::terminal::proxy_sha256(PROXY_URL))
    );
    assert_eq!(start["request_ip_address"], json!("198.51.100.7"));
    assert_eq!(start["cols"], json!(100));

    assert_eq!(
        ws.binary,
        vec![b"ok".to_vec()],
        "last output frame forwarded"
    );
    let frame: Value = serde_json::from_str(ws.frames.last().expect("login frame")).unwrap();
    assert_eq!(frame["t"], json!("login"));
    assert_eq!(frame["ok"], json!(true));
    assert_eq!(frame["environment"]["id"], json!(ENV));
    assert_eq!(
        frame["environment"]["onboarding_gate"],
        json!("onboarding_in_progress"),
        "a fresh login is gated, not released"
    );
    assert_eq!(ws.closed, Some(1000));
    assert_no_secret(&frame);
    assert_eq!(b.session_count(), 0);
}

#[tokio::test]
async fn disconnect_during_login_commit_still_drives_once() {
    let host = FakeHost::new(base_env("authorized"));
    host.begin_onboarding();
    host.io
        .lock()
        .push_back(json!({"login_complete": true, "environment": host.env.lock().clone()}));
    let sched = Arc::new(Sched::default());
    let p = panel(host.clone(), sched.clone());
    let b = bridge(&p, host.clone());
    b.set_on_login_complete(Some(p.login_complete_hook()));
    let mut browser = Browser {
        disconnect: Some(host.clone()),
        ..Default::default()
    };
    b.run_session(ENV, "", true, &mut browser).await;
    wait_until(|| host.onboarding()["status"] == "completed").await;
    assert!(browser.frames.is_empty());
    assert_eq!(host.payload_of("terminal-io").len(), 1);
    assert_eq!(host.payload_of("onboarding-step").len(), 3);
    assert_eq!(sched.syncs.lock()[0], "gemini_onboarding_gated");
}

#[tokio::test]
async fn concurrent_retries_claim_before_reset_and_release_after_error() {
    let mut env = base_env("authorized");
    env["profile"] = Value::Null;
    let host = FakeHost::new(env);
    host.begin_onboarding();
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let retry = PanelRequest::new("POST", &onboarding_path("/retry"));
    assert_eq!(p.handle(&retry).await.unwrap().status, 409);
    host.env.lock()["profile"] = json!("a".repeat(32));
    let (first, second) = tokio::join!(p.handle(&retry), p.handle(&retry));
    assert_eq!(first.unwrap().status, 200);
    assert_eq!(second.unwrap().status, 409);
    assert_eq!(host.payload_of("onboarding-reset").len(), 2);
    wait_until(|| host.onboarding()["status"] == "completed").await;
}

#[tokio::test]
async fn missing_subscription_never_skips_init() {
    let mut env = base_env("authorized");
    env["payload_mode"] = json!("crag_subscription");
    let host = FakeHost::new(env);
    let p = panel(host.clone(), Arc::new(Sched::default()));
    host.begin_onboarding();
    p.login_complete_hook()
        .on_login_complete(ENV, Some(host.answer()["environment"].clone()))
        .await;
    wait_until(|| host.onboarding()["status"] == "failed").await;
    assert_eq!(host.payload_of("get").len(), 1);
    assert_eq!(
        host.onboarding()["steps"]["init"]["error_code"],
        "gemini_onboarding_seat_unavailable"
    );
}

#[test]
fn rejects_encoded_redirects_and_quoted_credentials() {
    use vm2_gemini_admin::onboarding::redact;
    use vm2_gemini_admin::prefs::{safe_google_appeal_url, safe_google_validation_url};
    for key in ["code", "id_token", "access_token", "refresh_token"] {
        assert!(!redact(&json!({(key): "SENTINEL"}).to_string()).contains("SENTINEL"));
    }
    for query in [
        "%2563ode=sentinel",
        "id_token=test",
        "continue=x",
        "redirect_uri=x",
        "plt=eyJabc.def.sig",
    ] {
        assert!(
            safe_google_validation_url(Some(&json!(format!(
                "https://accounts.google.com/signin?{query}"
            ))))
            .is_none()
        );
        assert!(
            safe_google_appeal_url(Some(&json!(format!(
                "https://support.google.com/help?{query}"
            ))))
            .is_none()
        );
    }
    let real_continue = "https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_xyz-123";
    assert_eq!(
        safe_google_validation_url(Some(&json!(real_continue))).as_deref(),
        Some(real_continue)
    );
    assert!(
        safe_google_validation_url(Some(&json!(
            "https://accounts.google.com/o/oauth2/auth?sarp=1"
        )))
        .is_none()
    );
    let nested_chooser = "https://accounts.google.com/v3/signin/challenge/pwd?TL=abc&ifkv=def&continue=https%3A%2F%2Faccounts.google.com%2FAccountChooser%3Fcontinue%3Dhttps%253A%252F%252Fdevelopers.google.com%252Fgemini-code-assist%252Fauth%252Fauth_success_gemini";
    assert_eq!(
        safe_google_validation_url(Some(&json!(nested_chooser))).as_deref(),
        Some(nested_chooser)
    );
    assert_eq!(
        safe_google_appeal_url(Some(&json!(
            "https://support.google.com/accounts/answer/40039?hl=zh-CN"
        )))
        .as_deref(),
        Some("https://support.google.com/accounts/answer/40039?hl=zh-CN")
    );
    assert!(
        safe_google_validation_url(Some(&json!(
            "https://accounts.google.com/signin/continue?continue=https%3A%2F%2Fevil.example%2Fphish"
        )))
        .is_none()
    );
    let bare_authuser = "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini&sarp=1&scc=1&flowName=GlifWebSignIn&authuser";
    assert_eq!(
        safe_google_validation_url(Some(&json!(bare_authuser))).as_deref(),
        Some(bare_authuser)
    );
    let encoded_nested_bare_authuser = "https://accounts.google.com/signin/continue?sarp=1&continue=https%3A%2F%2Faccounts.google.com%2FAccountChooser%3Fcontinue%3Dhttps%253A%252F%252Fdevelopers.google.com%252Fgemini-code-assist%252Fauth%252Fauth_success_gemini%26authuser&plt=AKgnsbt7_xyz-123";
    assert_eq!(
        safe_google_validation_url(Some(&json!(encoded_nested_bare_authuser))).as_deref(),
        Some(encoded_nested_bare_authuser)
    );
    for bad_bare in [
        "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&code",
        "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&evil",
        "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&evil=",
    ] {
        assert!(
            safe_google_validation_url(Some(&json!(bad_bare))).is_none(),
            "unexpectedly accepted bare/empty key in {bad_bare}"
        );
    }
}

#[tokio::test]
async fn non_login_session_does_not_send_login_flag() {
    let host = FakeHost::new(base_env("authorized"));
    host.io
        .lock()
        .push_back(json!({"data": "", "closed": true}));
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let b = bridge(&p, host.clone());
    b.claim_session(ENV).unwrap();
    let mut ws = Browser::default();
    b.run_session(ENV, "", false, &mut ws).await;
    let start = host.payload_of("terminal-start").pop().unwrap();
    assert!(start.get("login").is_none());
    assert!(start.get("proxy_sha256").is_none());
    assert_eq!(ws.frames, vec![r#"{"t":"exit"}"#.to_owned()]);
}

#[test]
fn auth_stage_failure_keeps_host_stage_message() {
    let msg = vm2_gemini_admin::terminal::error_message(
        "gemini_authorization_unavailable",
        "challenge_wait",
    );
    assert!(msg.contains("未能在时限内获取 Google 授权链接"), "{msg}");
    // A stage that is not an auth stage falls back to the code's own message.
    let msg = vm2_gemini_admin::terminal::error_message("gemini_proxy_unavailable", "io");
    assert_eq!(msg, "需要绑定可用的 SOCKS5 / HTTP 代理");
}

// ------------------------------------------------------------------ Phase 2

fn onboarding_path(suffix: &str) -> String {
    format!("/api/panel/gemini/environments/{ENV}/onboarding{suffix}")
}

async fn get_onboarding(p: &Arc<GeminiPanel>) -> Value {
    let ans = p
        .handle(&PanelRequest::new("GET", &onboarding_path("")))
        .await
        .unwrap();
    assert_eq!(ans.status, 200, "{:?}", ans.body);
    ans.body.unwrap()["data"].clone()
}

async fn login_completes(p: &Arc<GeminiPanel>, host: &Arc<FakeHost>) {
    host.begin_onboarding();
    let env = host.env.lock().clone();
    let hook = p.login_complete_hook();
    let view = hook.on_login_complete(ENV, Some(env)).await.expect("view");
    assert_eq!(view["schedulable"], json!(false), "gated right after login");
}

#[tokio::test]
async fn full_onboarding_runs_three_steps_then_releases_scheduling() {
    let host = FakeHost::new(base_env("authorized"));
    host.outcomes.lock().extend([
        (
            "init".to_owned(),
            Ok(json!({"email": "a@example.test", "project_id": "proj-1", "plan": "Google AI Pro"})),
        ),
        (
            "probe_models".to_owned(),
            Ok(json!({"models_count": 2, "models_sample": ["gemini-3-flash", "gemini-3-pro"]})),
        ),
        (
            "smoke_chat".to_owned(),
            Ok(json!({"model": "gemini-3-flash", "reply_preview": "OK", "latency_ms": 900})),
        ),
    ]);
    let sched = Arc::new(Sched::default());
    let p = panel(host.clone(), sched.clone());
    login_completes(&p, &host).await;
    wait_until(|| host.onboarding()["status"] == json!("completed")).await;
    wait_until(|| {
        sched
            .syncs
            .lock()
            .iter()
            .any(|s| s == "gemini_onboarding_complete")
    })
    .await;

    let steps: Vec<String> = host
        .payload_of("onboarding-step")
        .iter()
        .map(|p| p["step"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(steps, ["init", "probe_models", "smoke_chat"]);
    for payload in host.payload_of("onboarding-step") {
        assert_eq!(payload["proxy_id"], json!("px-1"), "always the bound proxy");
        assert_eq!(
            payload["proxy_sha256"],
            json!(vm2_gemini_admin::terminal::proxy_sha256(PROXY_URL))
        );
    }
    assert_eq!(sched.cleared.lock().as_slice(), [ENV.to_owned()]);

    let data = get_onboarding(&p).await;
    assert_eq!(data["onboarding"]["status"], json!("completed"));
    assert_eq!(
        data["onboarding"]["steps"]["probe_models"]["models_count"],
        json!(2)
    );
    assert_eq!(
        data["onboarding"]["steps"]["smoke_chat"]["reply_preview"],
        json!("OK")
    );
    assert_eq!(data["environment"]["schedulable"], json!(true));
    assert_eq!(data["environment"]["onboarding_gate"], Value::Null);
    assert_no_secret(&data);
}

#[tokio::test]
async fn init_verification_failure_gates_and_keeps_credential() {
    let host = FakeHost::new(base_env("authorized"));
    host.outcomes.lock().push_back((
        "init".to_owned(),
        Err((
            "gemini_account_verification_required".to_owned(),
            json!({
                "upstream_reason": "VALIDATION_REQUIRED",
                "validation_url": "https://accounts.google.com/signin/continue?x=1",
                "error_message": "verify Bearer ya29.leaky-token please",
            }),
        )),
    ));
    let sched = Arc::new(Sched::default());
    let p = panel(host.clone(), sched.clone());
    login_completes(&p, &host).await;
    wait_until(|| host.onboarding()["status"] == json!("failed")).await;
    wait_until(|| {
        !host.ops().is_empty() && sched.syncs.lock().iter().any(|s| s == "gemini_onboarding")
    })
    .await;

    let data = get_onboarding(&p).await;
    let init = &data["onboarding"]["steps"]["init"];
    assert_eq!(init["status"], json!("failed"));
    assert_eq!(
        init["error_code"],
        json!("gemini_account_verification_required")
    );
    assert_eq!(init["upstream_reason"], json!("VALIDATION_REQUIRED"));
    assert_eq!(
        init["validation_url"],
        json!("https://accounts.google.com/signin/continue?x=1")
    );
    assert_eq!(data["environment"]["schedulable"], json!(false));
    assert_eq!(
        data["environment"]["onboarding_gate"],
        json!("onboarding_failed")
    );
    assert!(sched.cleared.lock().is_empty(), "not released");
    assert!(!host.ops().iter().any(|o| o == "logout" || o == "delete"));
    assert_eq!(
        host.env.lock()["profile"],
        json!("0123456789abcdef0123456789abcdef"),
        "credential kept"
    );
    assert!(
        host.payload_of("onboarding-step").len() == 1,
        "stopped at init"
    );
    assert_no_secret(&data);
}

#[tokio::test]
async fn probe_models_empty_gates_and_keeps_credential() {
    let host = FakeHost::new(base_env("authorized"));
    host.outcomes.lock().extend([
        ("init".to_owned(), Ok(json!({"project_id": "proj-1"}))),
        (
            "probe_models".to_owned(),
            Err(("gemini_models_empty".to_owned(), json!({}))),
        ),
    ]);
    let p = panel(host.clone(), Arc::new(Sched::default()));
    login_completes(&p, &host).await;
    wait_until(|| host.onboarding()["status"] == json!("failed")).await;
    let data = get_onboarding(&p).await;
    assert_eq!(
        data["onboarding"]["steps"]["probe_models"]["error_code"],
        json!("gemini_models_empty")
    );
    assert_eq!(data["onboarding"]["current_step"], json!("probe_models"));
    assert_eq!(data["environment"]["schedulable"], json!(false));
    assert!(!host.env.lock()["profile"].is_null());
}

#[tokio::test]
async fn smoke_failure_then_retry_resumes_from_failed_step_and_releases() {
    let host = FakeHost::new(base_env("authorized"));
    host.outcomes.lock().extend([
        ("init".to_owned(), Ok(json!({"project_id": "proj-1"}))),
        ("probe_models".to_owned(), Ok(json!({"models_count": 2}))),
        (
            "smoke_chat".to_owned(),
            Err(("gemini_inference_timeout".to_owned(), json!({}))),
        ),
    ]);
    let sched = Arc::new(Sched::default());
    let p = panel(host.clone(), sched.clone());
    login_completes(&p, &host).await;
    wait_until(|| host.onboarding()["status"] == json!("failed")).await;
    let data = get_onboarding(&p).await;
    assert_eq!(data["environment"]["schedulable"], json!(false));
    assert_eq!(
        data["onboarding"]["steps"]["smoke_chat"]["error_code"],
        json!("gemini_inference_timeout")
    );
    // The driver releases its per-environment claim after its final scheduler sync.
    wait_until(|| sched.syncs.lock().iter().any(|s| s == "gemini_onboarding")).await;

    host.outcomes.lock().push_back((
        "smoke_chat".to_owned(),
        Ok(json!({"model": "gemini-3-flash", "reply_preview": "OK"})),
    ));
    let before = host.payload_of("onboarding-step").len();
    let ans = p
        .handle(&PanelRequest::new("POST", &onboarding_path("/retry")).with_body("{}"))
        .await
        .unwrap();
    assert_eq!(ans.status, 200, "{:?}", ans.body);
    assert_eq!(ans.body.as_ref().unwrap()["data"]["started"], json!(true));
    wait_until(|| host.onboarding()["status"] == json!("completed")).await;
    let resumed: Vec<String> = host.payload_of("onboarding-step")[before..]
        .iter()
        .map(|p| p["step"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(resumed, ["smoke_chat"], "only the failed step re-ran");
    wait_until(|| sched.cleared.lock().len() == 1).await;
    let data = get_onboarding(&p).await;
    assert_eq!(data["environment"]["schedulable"], json!(true));
}

#[tokio::test]
async fn completed_onboarding_empty_retry_keeps_existing_restrictions() {
    let mut env = base_env("authorized");
    env["onboarding"] = json!({
        "status": "completed", "completed_at": "2026-01-01T00:00:00Z",
        "steps": {
            "init": {"status": "completed"},
            "probe_models": {"status": "completed"},
            "smoke_chat": {"status": "completed"}
        }
    });
    let host = FakeHost::new(env);
    let sched = Arc::new(Sched::default());
    let p = panel(host.clone(), sched.clone());
    let ans = p
        .handle(&PanelRequest::new("POST", &onboarding_path("/retry")).with_body("{}"))
        .await
        .unwrap();
    assert_eq!(ans.status, 200);
    assert_eq!(ans.body.unwrap()["data"]["started"], false);
    assert!(host.payload_of("onboarding-step").is_empty());
    assert!(
        sched.cleared.lock().is_empty(),
        "no credential was replaced"
    );
    assert!(sched.syncs.lock().is_empty());
}

#[tokio::test]
async fn single_step_retry_pauses_until_the_next_explicit_retry() {
    let host = FakeHost::new(base_env("authorized"));
    host.begin_onboarding();
    let sched = Arc::new(Sched::default());
    let p = panel(host.clone(), sched.clone());
    let steps = ["init", "probe_models", "smoke_chat"];
    for (index, step) in steps.iter().enumerate() {
        let retry = PanelRequest::new("POST", &onboarding_path("/retry"))
            .with_body(r#"{"single_step":true}"#);
        assert_eq!(p.handle(&retry).await.unwrap().status, 200);
        wait_until(|| {
            sched
                .syncs
                .lock()
                .iter()
                .filter(|s| *s == "gemini_onboarding")
                .count()
                == index + 1
        })
        .await;
        let calls = host.payload_of("onboarding-step");
        assert_eq!(calls.len(), index + 1);
        assert_eq!(calls[index]["step"], *step);
        let data = get_onboarding(&p).await;
        let ob = &data["onboarding"];
        assert_eq!(ob["steps"][*step]["status"], "completed");
        if let Some(next) = steps.get(index + 1) {
            assert_eq!(ob["status"], "pending");
            assert_eq!(ob["current_step"], *next);
            for pending in &steps[index + 1..] {
                assert_eq!(ob["steps"][*pending]["status"], "pending");
            }
            assert_eq!(data["environment"]["schedulable"], false);
            assert!(sched.cleared.lock().is_empty());
        } else {
            assert_eq!(ob["status"], "completed");
            assert_eq!(*sched.cleared.lock(), [ENV]);
        }
        assert_no_secret(&data);
    }
}

#[tokio::test]
async fn single_step_rejects_non_boolean_before_reset() {
    let host = FakeHost::new(base_env("authorized"));
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let retry = PanelRequest::new("POST", &onboarding_path("/retry"))
        .with_body(r#"{"single_step":"true"}"#);
    assert_eq!(p.handle(&retry).await.unwrap().status, 400);
    assert!(host.payload_of("onboarding-reset").is_empty());
}

#[tokio::test]
async fn failed_init_syncs_email_and_only_exposes_safe_checks() {
    #[derive(Default)]
    struct Slots(Mutex<Vec<Value>>);
    impl vm2_gemini_admin::collab::SlotSync for Slots {
        fn sync_slot_and_lifecycle(&self, env: &Value, opts: &Value) {
            assert_ne!(opts["loaded"], true);
            self.0.lock().push(env["account"]["email"].clone());
        }
    }
    for step in ["loadCodeAssist", "onboardUser", "poll", "reloadCodeAssist"] {
        let mut env = base_env("authorized");
        env["account"]["email"] = json!("a@example.test");
        let host = FakeHost::new(env);
        host.outcomes.lock().push_back((
            "init".into(),
            Err((
                "gemini_client_unsupported".into(),
                json!({"seat_reused":true, "checks":[{
                    "step":step,"http_status":200,"rpc_code":7,"has_project":false,
                    "has_tier":true,"reasons":["UNSUPPORTED_CLIENT",PROXY_URL],
                    "checked_at":"2030-01-01T00:00:00+00:00","raw":PROXY_URL
                },{"step":PROXY_URL}]}),
            )),
        ));
        let slots = Arc::new(Slots::default());
        let sched = Arc::new(Sched::default());
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.proxy_pool = Some(Arc::new(Pool));
        deps.slot_sync = slots.clone();
        deps.scheduler = sched.clone();
        let p = Arc::new(GeminiPanel::new(deps));
        login_completes(&p, &host).await;
        wait_until(|| sched.syncs.lock().iter().any(|s| s == "gemini_onboarding")).await;
        assert_eq!(*slots.0.lock(), [json!("a@example.test")]);
        assert!(sched.cleared.lock().is_empty());
        let data = get_onboarding(&p).await;
        let init = &data["onboarding"]["steps"]["init"];
        assert_eq!(init["seat_reused"], true);
        assert_eq!(init["checks"].as_array().unwrap().len(), 1);
        let check = &init["checks"][0];
        assert_eq!(check["step"], step);
        assert_eq!(check["rpc_code"], 7);
        assert_eq!(check["reasons"], json!(["UNSUPPORTED_CLIENT"]));
        assert_no_secret(&data);
    }
}

#[tokio::test]
async fn retry_from_init_reruns_everything_and_needs_credential() {
    let host = FakeHost::new(base_env("authorized"));
    host.begin_onboarding();
    host.env.lock()["onboarding"]["status"] = json!("failed");
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let ans = p
        .handle(
            &PanelRequest::new("POST", &onboarding_path("/retry"))
                .with_body(r#"{"from_failed":false}"#),
        )
        .await
        .unwrap();
    assert_eq!(ans.status, 200);
    wait_until(|| host.onboarding()["status"] == json!("completed")).await;

    // No credential on disk: the retry is refused with gemini_oauth_required.
    let mut env = base_env("reauth_required");
    env["profile"] = Value::Null;
    let host = FakeHost::new(env);
    host.begin_onboarding();
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let ans = p
        .handle(&PanelRequest::new("POST", &onboarding_path("/retry")))
        .await
        .unwrap();
    assert_eq!(ans.status, 409);
    assert_eq!(
        ans.body.unwrap()["error"]["code"],
        json!("gemini_oauth_required")
    );
}

#[tokio::test]
async fn crag_seat_unavailable_fails_init_without_touching_credential() {
    struct NoSeat;
    #[async_trait]
    impl vm2_gemini_admin::collab::GeminiSubscriptionApi for NoSeat {
        async fn ensure_environment_seat(&self, _env_id: &str, _env: &Value) -> bool {
            false
        }
        async fn release_environment(
            &self,
            _env_id: &str,
            _ignore_missing: bool,
            _defer_on_failure: bool,
        ) -> Result<Value, PanelError> {
            Ok(json!({}))
        }
    }
    let mut env = base_env("authorized");
    env["payload_mode"] = json!("crag_subscription");
    env["crag_license"] = json!({"valid": false, "seat_required": true});
    let host = FakeHost::new(env);
    let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    deps.subscription = Some(Arc::new(NoSeat));
    let p = Arc::new(GeminiPanel::new(deps));
    login_completes(&p, &host).await;
    wait_until(|| host.onboarding()["status"] == json!("failed")).await;
    assert_eq!(
        host.onboarding()["steps"]["init"]["error_code"],
        json!("gemini_onboarding_seat_unavailable")
    );
    let seat = &host.payload_of("onboarding-step")[0]["seat"];
    assert_eq!(seat["bound"], json!(false));
    assert!(!host.env.lock()["profile"].is_null());
}

#[tokio::test]
async fn legacy_authorized_environment_without_onboarding_is_not_gated() {
    let mut env = base_env("authorized");
    env["models"] = json!(["gemini-3-flash"]);
    env["models_discovered"] = json!(true);
    let host = FakeHost::new(env);
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let data = get_onboarding(&p).await;
    assert_eq!(data["onboarding"], Value::Null);
    assert_eq!(data["environment"]["schedulable"], json!(true));
    assert!(data["environment"].get("onboarding_gate").is_none());
}

#[test]
fn sanitized_view_drops_unsafe_urls_and_redacts_free_text() {
    let raw = json!({
        "status": "failed",
        "current_step": "init",
        "attempt": "secret-attempt-id",
        "steps": {
            "init": {
                "status": "failed",
                "error_code": "gemini_account_verification_required",
                "error_message": "token ya29.abc refresh 1//0abcdefghijk id_token=eyJhbGciOiJSUzI1NiJ9.payload.sig proxy socks5h://u:p@1.2.3.4:1080 code=4/xyz",
                "validation_url": "https://evil.example/phish",
                "appeal_url": "javascript:alert(1)",
                "upstream_reason": "bad reason!",
            }
        }
    });
    let v = vm2_gemini_admin::onboarding::sanitized(Some(&raw)).unwrap();
    assert!(v.get("attempt").is_none());
    let init = &v["steps"]["init"];
    assert_eq!(init["validation_url"], Value::Null);
    assert_eq!(init["appeal_url"], Value::Null);
    assert_eq!(init["upstream_reason"], Value::Null);
    assert_no_secret(&v);
    let msg = init["error_message"].as_str().unwrap();
    assert!(!msg.contains("u:p@"), "{msg}");
    assert!(!msg.contains("eyJhbGciOiJSUzI1NiJ9"), "{msg}");
    assert_eq!(v["steps"]["smoke_chat"]["status"], json!("pending"));
}

#[tokio::test]
async fn background_reconcile_warm_and_usage_probe_skip_onboarding_gated_environments() {
    let mut gated = base_env("authorized");
    gated["onboarding"] = json!({
        "status": "failed",
        "current_step": "smoke_chat",
        "steps": {
            "token_exchange": {"status": "completed"},
            "init": {"status": "completed"},
            "probe_models": {"status": "completed"},
            "smoke_chat": {"status": "failed", "error_code": "gemini_inference_timeout"}
        }
    });
    gated["models"] = json!(["gemini-3-flash"]);
    gated["models_discovered"] = json!(true);

    // 1. reconcile_account_check never unlocks or clears unschedulable for a gated env.
    let sched = Arc::new(Sched::default());
    let prefs = vm2_gemini_admin::prefs::SlotPrefs::in_memory(Arc::new(|| 1_000));
    prefs.mark_unschedulable(ENV, "reauth_required", "prior", &serde_json::Map::new());
    struct NoSlotSync;
    impl vm2_gemini_admin::collab::SlotSync for NoSlotSync {}
    let ctx = vm2_gemini_admin::reconcile::ReconcileCtx {
        prefs: &prefs,
        scheduler: sched.as_ref(),
        slot_sync: &NoSlotSync,
        reaper: None,
        routing: json!({}),
        now_ms: 1_000,
    };
    let changed =
        vm2_gemini_admin::reconcile::reconcile_account_check(&ctx, ENV, &gated, None, true);
    assert!(
        !changed,
        "gated env must not be reconciled into schedulable"
    );
    assert!(
        prefs.resolved(ENV)["unschedulable"].is_object(),
        "prior unschedulable stays intact until onboarding completes"
    );

    // 2. usage_probe skips gated environments.
    assert!(
        !vm2_gemini_admin::usage_probe::is_usage_probe_target(&gated, &[], true),
        "usage probe must skip onboarding-gated env"
    );
    let mut legacy = base_env("authorized");
    legacy["models"] = json!(["gemini-3-flash"]);
    legacy["models_discovered"] = json!(true);
    assert!(
        vm2_gemini_admin::usage_probe::is_usage_probe_target(&legacy, &[], true),
        "legacy authorized env without onboarding remains eligible"
    );

    // 3. Background::warm_environments and check_accounts skip gated environments (never call warm/refresh).
    struct ListHost {
        envs: Value,
        calls: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl HostApi for ListHost {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            self.calls.lock().push(op.to_owned());
            match op {
                "list" => Ok(json!({
                    "payload_state": "installed",
                    "payload_mode": "legacy_release",
                    "environments": self.envs,
                })),
                other => Err(PanelError::host(&format!("unexpected_bg_op:{other}"), 500)),
            }
        }
    }
    let list_host = Arc::new(ListHost {
        envs: json!([gated]),
        calls: Mutex::new(Vec::new()),
    });
    let mut deps = GeminiPanelDeps::new(list_host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    let bg_panel = Arc::new(GeminiPanel::new(deps));
    let bg = vm2_gemini_admin::background::Background { panel: bg_panel };

    let warm_rep = bg.warm_environments().await;
    assert_eq!(warm_rep["skipped"], json!(1));
    assert_eq!(warm_rep["warmed"], json!(0));
    let check_rep = bg.check_accounts(Duration::ZERO).await;
    assert_eq!(check_rep["skipped"], json!(1));
    assert_eq!(check_rep["checked"], json!(0));
    assert_eq!(list_host.calls.lock().as_slice(), ["list", "list"]);
}

#[tokio::test]
async fn p1_8_gemini_auto_allocate_proxy_and_platform_fallback_matrix() {
    use vm2_gemini_admin::collab::SupplierTags;
    use vm2_gemini_admin::supplier::TagError;

    struct MatrixPool {
        owned: Vec<Value>,
        platform: Vec<Value>,
    }
    impl ProxyPoolView for MatrixPool {
        fn proxies(&self, owner: Option<&str>) -> Vec<Value> {
            match owner {
                Some(_) => self.owned.clone(),
                None => self.platform.clone(),
            }
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            self.owned
                .iter()
                .chain(self.platform.iter())
                .find(|p| p["id"].as_str() == Some(id))
                .cloned()
        }
    }

    struct MatrixTags {
        fallback: bool,
    }
    impl SupplierTags for MatrixTags {
        fn get(&self, _id: &str) -> Option<Value> {
            None
        }
        fn map(&self) -> std::collections::HashMap<String, Value> {
            std::collections::HashMap::new()
        }
        fn set(&self, _id: &str, _value: Option<&Value>) -> Option<Value> {
            None
        }
        fn afo_mode(&self) -> bool {
            true
        }
        fn allow_platform_proxy_fallback(&self) -> bool {
            self.fallback
        }
        fn allow_external_owner_ids(&self) -> bool {
            true
        }
        fn apply_from_body(
            &self,
            _id: &str,
            _body: &Value,
            fallback_owner: Option<&str>,
            default_source: &str,
        ) -> Result<Option<Value>, TagError> {
            assert_eq!(default_source, "afo");
            assert_eq!(fallback_owner, Some("afo-sup-1"));
            Ok(Some(json!({ "external_source": "afo" })))
        }
    }

    struct CreateCaptureHost {
        created_proxies: Mutex<Vec<Option<String>>>,
    }
    #[async_trait]
    impl HostApi for CreateCaptureHost {
        async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
            match op {
                "list" => Ok(json!({ "environments": [] })),
                "create" => {
                    let pid = payload
                        .get("proxy_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    self.created_proxies.lock().push(pid.clone());
                    Ok(json!({
                        "id": "gem-created-1",
                        "name": payload["name"],
                        "status": "stopped",
                        "proxy_id": pid,
                        "auth_state": "unverified",
                        "auth_method": "oauth",
                        "computer_profile": {}
                    }))
                }
                _ => Ok(json!({})),
            }
        }
    }

    let make_req = |body: Value| {
        PanelRequest::new("POST", "/api/panel/gemini/environments")
            .with_body(serde_json::to_string(&body).unwrap())
    };
    let plat_proxy = json!({
        "id": "px-plat-1",
        "enabled": true,
        "status": "online",
        "geo_ip": "1.2.3.4",
        "host": "1.2.3.4",
        "port": 1080,
        "url": "socks5h://1.2.3.4:1080"
    });
    let owned_proxy = json!({
        "id": "px-own-1",
        "enabled": true,
        "status": "online",
        "owner_user_id": "afo-sup-1",
        "geo_ip": "5.6.7.8",
        "host": "5.6.7.8",
        "port": 1080,
        "url": "socks5h://5.6.7.8:1080"
    });

    // Case 1: global fallback=false + external owner + auto_allocate_proxy=true + platform-only proxy
    // -> Node treats explicit auto_allocate_proxy:true as per-request fallback opt-in -> MUST allocate px-plat-1!
    let host1 = Arc::new(CreateCaptureHost {
        created_proxies: Mutex::new(Vec::new()),
    });
    let mut deps1 = GeminiPanelDeps::new(host1.clone(), Arc::new(NoMaint));
    deps1.proxy_pool = Some(Arc::new(MatrixPool {
        owned: vec![],
        platform: vec![plat_proxy.clone()],
    }));
    deps1.supplier_tags = Some(Arc::new(MatrixTags { fallback: false }));
    let panel1 = Arc::new(GeminiPanel::new(deps1));
    let ans1 = panel1
        .handle(&make_req(json!({
            "name": "case1",
            "owner_user_id": "afo-sup-1",
            "auto_allocate_proxy": true
        })))
        .await
        .unwrap();
    assert_eq!(ans1.status, 200, "body={:?}", ans1.body);
    assert_eq!(
        host1.created_proxies.lock()[0].as_deref(),
        Some("px-plat-1")
    );

    // Case 2: global fallback=true + external owner + auto_allocate_proxy OMITTED + platform-only proxy
    // -> Node allocates automatically (`auto_allocate_proxy === true || allow_platform_proxy_fallback`)!
    let host2 = Arc::new(CreateCaptureHost {
        created_proxies: Mutex::new(Vec::new()),
    });
    let mut deps2 = GeminiPanelDeps::new(host2.clone(), Arc::new(NoMaint));
    deps2.proxy_pool = Some(Arc::new(MatrixPool {
        owned: vec![],
        platform: vec![plat_proxy.clone()],
    }));
    deps2.supplier_tags = Some(Arc::new(MatrixTags { fallback: true }));
    let panel2 = Arc::new(GeminiPanel::new(deps2));
    let ans2 = panel2
        .handle(&make_req(json!({
            "name": "case2",
            "owner_user_id": "afo-sup-1"
        })))
        .await
        .unwrap();
    assert_eq!(ans2.status, 200, "body={:?}", ans2.body);
    assert_eq!(
        host2.created_proxies.lock()[0].as_deref(),
        Some("px-plat-1")
    );

    // Case 3: owned proxy available -> owned proxy chosen before platform proxy.
    let host3 = Arc::new(CreateCaptureHost {
        created_proxies: Mutex::new(Vec::new()),
    });
    let mut deps3 = GeminiPanelDeps::new(host3.clone(), Arc::new(NoMaint));
    deps3.proxy_pool = Some(Arc::new(MatrixPool {
        owned: vec![owned_proxy],
        platform: vec![plat_proxy],
    }));
    deps3.supplier_tags = Some(Arc::new(MatrixTags { fallback: true }));
    let panel3 = Arc::new(GeminiPanel::new(deps3));
    let ans3 = panel3
        .handle(&make_req(json!({
            "name": "case3",
            "owner_user_id": "afo-sup-1"
        })))
        .await
        .unwrap();
    assert_eq!(ans3.status, 200, "body={:?}", ans3.body);
    assert_eq!(host3.created_proxies.lock()[0].as_deref(), Some("px-own-1"));

    // Case 4: no exits available with auto_allocate_proxy=true -> 409 gemini_no_unique_proxy.
    let host4 = Arc::new(CreateCaptureHost {
        created_proxies: Mutex::new(Vec::new()),
    });
    let mut deps4 = GeminiPanelDeps::new(host4.clone(), Arc::new(NoMaint));
    deps4.proxy_pool = Some(Arc::new(MatrixPool {
        owned: vec![],
        platform: vec![],
    }));
    deps4.supplier_tags = Some(Arc::new(MatrixTags { fallback: true }));
    let panel4 = Arc::new(GeminiPanel::new(deps4));
    let ans4 = panel4
        .handle(&make_req(json!({
            "name": "case4",
            "owner_user_id": "afo-sup-1",
            "auto_allocate_proxy": true
        })))
        .await
        .unwrap();
    assert_eq!(ans4.status, 409, "body={:?}", ans4.body);

    // Case 5: global fallback=false + auto_allocate_proxy omitted -> does NOT auto-allocate (400 invalid env).
    let ans5 = panel1
        .handle(&make_req(json!({
            "name": "case5",
            "owner_user_id": "afo-sup-1"
        })))
        .await
        .unwrap();
    assert_eq!(ans5.status, 400, "body={:?}", ans5.body);
}

#[tokio::test]
async fn onboarding_status_self_heals_failed_smoke_chat_validation_url() {
    let verify_url = "https://accounts.google.com/v3/signin/continue?plt=AKgnsbt7&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&sarp=1&scc=1";
    let mut env = base_env("authorized");
    env["onboarding"] = json!({
        "status": "failed",
        "current_step": "smoke_chat",
        "steps": {
            "token_exchange": {"status": "completed"},
            "init": {"status": "completed"},
            "probe_models": {"status": "completed", "models_count": 4},
            "smoke_chat": {
                "status": "failed",
                "error_code": "gemini_account_verification_required",
                "error_message": "Verify your account to continue.",
                "model": "gemini-4-hydrogen"
            }
        }
    });

    struct HealHost {
        env: Value,
        calls: Mutex<Vec<(String, Value)>>,
        verify_url: &'static str,
    }

    #[async_trait]
    impl HostApi for HealHost {
        async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
            self.calls.lock().push((op.to_owned(), payload.clone()));
            match op {
                "onboarding-get" => Ok(json!({
                    "environment": self.env,
                    "onboarding": self.env["onboarding"],
                    "running": false,
                })),
                "resolve-validation-url" => {
                    assert_eq!(payload["id"], json!(ENV));
                    assert_eq!(payload["model"], json!("gemini-4-hydrogen"));
                    let mut healed_env = self.env.clone();
                    healed_env["account"]["eligibility"] = json!("verification_required");
                    healed_env["account"]["validation_url"] = json!(self.verify_url);
                    healed_env["onboarding"]["steps"]["smoke_chat"]["validation_url"] =
                        json!(self.verify_url);
                    Ok(json!({
                        "validation_url": self.verify_url,
                        "onboarding": healed_env["onboarding"],
                        "environment": healed_env,
                    }))
                }
                other => Err(PanelError::host(&format!("unexpected:{other}"), 500)),
            }
        }
    }

    let heal_host = Arc::new(HealHost {
        env,
        calls: Mutex::new(Vec::new()),
        verify_url,
    });
    let mut deps = GeminiPanelDeps::new(heal_host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    deps.scheduler = Arc::new(Sched::default());
    let p = Arc::new(GeminiPanel::new(deps));

    let data = get_onboarding(&p).await;
    assert_eq!(
        data["onboarding"]["steps"]["smoke_chat"]["validation_url"],
        json!(verify_url)
    );
    assert_eq!(data["environment"]["validation_url"], json!(verify_url));
    let calls = heal_host.calls.lock();
    assert_eq!(calls[0].0, "onboarding-get");
    assert_eq!(calls[1].0, "resolve-validation-url");
}

async fn read_http_message(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut tmp).await.expect("read http headers");
        assert!(n > 0, "unexpected eof before http headers complete");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = head_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| val.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.expect("read http body");
        assert!(n > 0, "unexpected eof before http body complete");
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[header_end..header_end + content_len].to_vec();
    (head_str, body)
}

#[tokio::test]
async fn onboarding_and_inventory_recover_validation_url_via_rust_bound_proxy_when_host_lacks_resolve_op()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use vm2_gemini_admin::validation_probe::ValidationProbeConfig;

    let verify_url = "https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_rust_fallback";

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let _upstream_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = upstream_listener.accept().await {
            tokio::spawn(async move {
                let (head, body) = read_http_message(&mut sock).await;
                let mut lines = head.lines();
                let req_line = lines.next().unwrap_or("");
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let has_auth = head.lines().any(|l| {
                    l.to_ascii_lowercase()
                        .starts_with("authorization: bearer ya29.test_access_token")
                });
                let has_hub_ua = head.lines().any(|l| {
                    l.to_ascii_lowercase()
                        .starts_with("user-agent: antigravity/hub/")
                });

                let (status, content_type, resp_body) = if !has_auth || !has_hub_ua {
                    (
                        "401 Unauthorized",
                        "application/json",
                        r#"{"error":{"code":401,"message":"bad headers"}}"#.to_owned(),
                    )
                } else if target == "/v1internal:fetchAvailableModels" {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "models": {
                                "gemini-4-hydrogen": {
                                    "displayName": "Gemini 4 Hydrogen",
                                    "model": "MODEL_PLACEHOLDER_M4_HYDROGEN",
                                    "modelProvider": "MODEL_PROVIDER_GOOGLE",
                                    "recommended": false
                                },
                                "gemini-3.8-flash-low": {
                                    "displayName": "Gemini 3.8 Flash (Low)",
                                    "model": "MODEL_PLACEHOLDER_M38",
                                    "modelProvider": "MODEL_PROVIDER_GOOGLE",
                                    "recommended": true
                                }
                            }
                        })
                        .to_string(),
                    )
                } else if target == "/v1internal:streamGenerateContent?alt=sse" {
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let valid_envelope = parsed.get("model").and_then(Value::as_str)
                        == Some("gemini-3.8-flash-low")
                        && parsed.get("project").and_then(Value::as_str)
                            == Some("aicode-consumers")
                        && parsed.get("userAgent").and_then(Value::as_str) == Some("antigravity")
                        && parsed
                            .get("requestId")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.starts_with("agent/"))
                        && parsed["request"]["contents"][0]["parts"][0]["text"].as_str()
                            == Some("hi");
                    if !valid_envelope {
                        (
                            "400 Bad Request",
                            "application/json",
                            r#"{"error":{"code":400,"message":"invalid envelope or synthetic model"}}"#
                                .to_owned(),
                        )
                    } else {
                        let sse_err = json!({
                            "error": {
                                "code": 403,
                                "message": "Verify your account to continue.",
                                "status": "PERMISSION_DENIED",
                                "details": [{
                                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                    "reason": "VALIDATION_REQUIRED",
                                    "domain": "cloudcode-pa.googleapis.com",
                                    "metadata": {
                                        "validation_url": verify_url
                                    }
                                }]
                            }
                        });
                        (
                            "403 Forbidden",
                            "text/event-stream",
                            format!("data: {sse_err}\r\n\r\n").replace("\r\n\r\n", "\n\n"),
                        )
                    }
                } else {
                    (
                        "404 Not Found",
                        "application/json",
                        r#"{"error":{"code":404}}"#.to_owned(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_srv = Arc::clone(&proxy_hits);
    let expected_prefix = format!("http://{upstream_addr}");
    let _proxy_task = tokio::spawn(async move {
        while let Ok((mut client_sock, _)) = proxy_listener.accept().await {
            let hits = Arc::clone(&proxy_hits_srv);
            let exp_prefix = expected_prefix.clone();
            tokio::spawn(async move {
                let (head, body) = read_http_message(&mut client_sock).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let mut lines = head.lines();
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("POST");
                let abs_uri = parts.next().unwrap_or("");
                let path = abs_uri
                    .strip_prefix(&exp_prefix)
                    .expect("proxy must target test upstream");
                let mut outbound = tokio::net::TcpStream::connect(upstream_addr).await.unwrap();
                let mut rebuilt = format!("{method} {path} HTTP/1.1\r\n");
                for h in lines {
                    if h.trim().is_empty()
                        || h.to_ascii_lowercase().starts_with("connection:")
                        || h.to_ascii_lowercase().starts_with("proxy-connection:")
                    {
                        continue;
                    }
                    rebuilt.push_str(h);
                    rebuilt.push_str("\r\n");
                }
                rebuilt.push_str("Connection: close\r\n\r\n");
                outbound.write_all(rebuilt.as_bytes()).await.unwrap();
                outbound.write_all(&body).await.unwrap();
                let mut resp = Vec::new();
                outbound.read_to_end(&mut resp).await.unwrap();
                let _ = client_sock.write_all(&resp).await;
            });
        }
    });

    let proxy_url_str = format!("http://proxy.example:{}", proxy_addr.port());
    struct LocalHttpPool(String);
    impl ProxyPoolView for LocalHttpPool {
        fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
            vec![json!({"id": "px-1", "enabled": true, "status": "ok"})]
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            (id == "px-1").then(|| json!({"url": self.0}))
        }
    }

    let mut env = base_env("authorized");
    env["name"] = json!("CRAGGemini");
    env["account"]["email"] = json!("asdreqwr8@gmail.com");
    env["account"]["eligibility"] = json!("eligible");
    env["account"]["project_id"] = json!("aicode-consumers");
    env["onboarding_gate"] = json!("onboarding_failed");
    env["onboarding"] = json!({
        "run_id": "aabbccdd11223344aabbccdd11223344",
        "status": "failed",
        "current_step": "smoke_chat",
        "steps": {
            "token_exchange": { "status": "completed" },
            "init": { "status": "completed", "email": "asdreqwr8@gmail.com", "project_id": "aicode-consumers" },
            "probe_models": { "status": "completed", "models_count": 4 },
            "smoke_chat": {
                "status": "failed",
                "error_code": "gemini_account_verification_required",
                "error_message": "Verify your account to continue.",
                "model": "gemini-4-hydrogen"
            }
        }
    });

    struct UnupgradedHost {
        env: Value,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HostApi for UnupgradedHost {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            self.calls.lock().push(op.to_owned());
            match op {
                "resolve-validation-url" => {
                    Err(PanelError::host("gemini_host_protocol_error", 404))
                }
                "credential-json" => Ok(json!({
                    "id": ENV,
                    "auth_method": "oauth",
                    "format": "antigravity_oauth_token",
                    "has_refresh_token": true,
                    "credential": {
                        "token": {
                            "access_token": "ya29.test_access_token",
                            "refresh_token": "1//0gtest_refresh_token_123456",
                            "expiry": "2099-01-01T00:00:00Z"
                        },
                        "project_id": "aicode-consumers",
                        "principal_email": "asdreqwr8@gmail.com"
                    }
                })),
                "onboarding-get" => Ok(json!({
                    "environment": self.env,
                    "onboarding": self.env["onboarding"],
                    "running": false,
                })),
                "get" => Ok(self.env.clone()),
                "list" => Ok(json!({ "environments": [self.env.clone()] })),
                "usage" => Ok(json!({})),
                other => Err(PanelError::host(&format!("unexpected:{other}"), 500)),
            }
        }
    }

    let host = Arc::new(UnupgradedHost {
        env,
        calls: Mutex::new(Vec::new()),
    });
    let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(LocalHttpPool(proxy_url_str)));
    deps.scheduler = Arc::new(Sched::default());
    deps.validation_probe = Some(
        ValidationProbeConfig::for_test(
            vec![format!("http://{upstream_addr}/v1internal:")],
            format!("http://{upstream_addr}/token"),
        )
        .with_test_resolve("proxy.example", proxy_addr),
    );
    let p = Arc::new(GeminiPanel::new(deps));

    // 1. Poll onboarding endpoint: host returns 404 on resolve-validation-url -> Rust fallback probes via bound proxy.
    let ob_data = get_onboarding(&p).await;
    assert_eq!(
        ob_data["onboarding"]["steps"]["smoke_chat"]["validation_url"],
        json!(verify_url)
    );
    assert_eq!(ob_data["environment"]["validation_url"], json!(verify_url));
    assert!(
        proxy_hits.load(Ordering::SeqCst) >= 2,
        "expected fetchAvailableModels + streamGenerateContent routed through bound proxy"
    );

    // 2. Inventory list & environment detail overlay cached URLs without re-probing credential-json.
    let cred_calls_before = host
        .calls
        .lock()
        .iter()
        .filter(|op| op.as_str() == "credential-json")
        .count();
    assert_eq!(cred_calls_before, 1);

    let inv_ans = p
        .handle(&PanelRequest::new("GET", "/api/panel/gemini"))
        .await
        .unwrap();
    assert_eq!(inv_ans.status, 200);
    let inv_env = &inv_ans.body.as_ref().unwrap()["data"]["environments"][0];
    assert_eq!(inv_env["validation_url"], json!(verify_url));
    assert_eq!(
        inv_env["onboarding"]["steps"]["smoke_chat"]["validation_url"],
        json!(verify_url)
    );

    let detail_ans = p
        .handle(&PanelRequest::new(
            "GET",
            &format!("/api/panel/gemini/environments/{ENV}"),
        ))
        .await
        .unwrap();
    assert_eq!(detail_ans.status, 200);
    let detail_env = &detail_ans.body.as_ref().unwrap()["data"];
    assert_eq!(detail_env["validation_url"], json!(verify_url));
    assert_eq!(
        detail_env["onboarding"]["steps"]["smoke_chat"]["validation_url"],
        json!(verify_url)
    );

    let cred_calls_after = host
        .calls
        .lock()
        .iter()
        .filter(|op| op.as_str() == "credential-json")
        .count();
    assert_eq!(
        cred_calls_after, 1,
        "cached resolved_action_urls must serve inventory/detail without re-probing credential-json"
    );
}

#[tokio::test]
async fn onboarding_status_heals_missing_appeal_url_even_when_validation_url_present() {
    let appeal_url = "https://support.google.com/accounts/contact/disabled2";
    let stale_verify_url = "https://accounts.google.com/signin/continue?sarp=1&plt=stale";
    let mut env = base_env("authorized");
    env["name"] = json!("acc-suspended");
    env["account"]["email"] = json!("susp@example.com");
    env["account"]["eligibility"] = json!("ineligible");
    env["account"]["error_code"] = json!("gemini_account_suspended");
    env["account"]["validation_url"] = json!(stale_verify_url);
    env["onboarding_gate"] = json!("onboarding_failed");
    env["onboarding"] = json!({
        "run_id": "run-susp-1",
        "status": "failed",
        "current_step": "smoke_chat",
        "steps": {
            "token_exchange": { "status": "completed" },
            "init": { "status": "completed" },
            "probe_models": { "status": "completed", "models_count": 4 },
            "smoke_chat": {
                "status": "failed",
                "model": "gemini-4-hydrogen",
                "error_code": "gemini_account_suspended",
                "error_message": "Your account has been suspended.",
                "validation_url": stale_verify_url
            }
        }
    });

    struct AppealHealHost {
        env: Value,
        calls: Mutex<Vec<String>>,
        appeal_url: &'static str,
    }

    #[async_trait]
    impl HostApi for AppealHealHost {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            self.calls.lock().push(op.to_owned());
            match op {
                "onboarding-get" => Ok(json!({
                    "environment": self.env,
                    "onboarding": self.env["onboarding"],
                    "running": false,
                })),
                "resolve-validation-url" => {
                    let mut healed_env = self.env.clone();
                    healed_env["account"]["appeal_url"] = json!(self.appeal_url);
                    healed_env["onboarding"]["steps"]["smoke_chat"]["appeal_url"] =
                        json!(self.appeal_url);
                    Ok(json!({
                        "appeal_url": self.appeal_url,
                        "onboarding": healed_env["onboarding"],
                        "environment": healed_env,
                    }))
                }
                other => Err(PanelError::host(&format!("unexpected:{other}"), 500)),
            }
        }
    }

    let heal_host = Arc::new(AppealHealHost {
        env,
        calls: Mutex::new(Vec::new()),
        appeal_url,
    });
    let mut deps = GeminiPanelDeps::new(heal_host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    deps.scheduler = Arc::new(Sched::default());
    let p = Arc::new(GeminiPanel::new(deps));

    let data = get_onboarding(&p).await;
    assert_eq!(
        data["onboarding"]["steps"]["smoke_chat"]["appeal_url"],
        json!(appeal_url)
    );
    assert_eq!(data["environment"]["appeal_url"], json!(appeal_url));
    assert_eq!(
        *heal_host.calls.lock(),
        vec!["onboarding-get", "resolve-validation-url"]
    );
}

#[tokio::test]
async fn workspace_team_skips_usage_probe_and_grant_revoked_skips_periodic_check() {
    let ws_env = json!({
        "id": "gemini-ws-team",
        "proxy_id": "px-1",
        "auth_state": "authorized",
        "auth_method": "oauth",
        "models": ["gemini-4-neon", "gemini-4-hydrogen"],
        "models_discovered": true,
        "account": {
            "state": "ok",
            "plan": "Gemini Teams Premium",
            "plan_id": "ws-gemini-teams-premium-tier",
            "quota_groups": [],
            "quotas": [
                { "model": "tab_flash_lite_preview", "remaining_fraction": 1, "reset_at": null }
            ],
            "usage_source": "agy_usage",
            "usage_groups": [
                { "name": "Gemini Models", "description": "Managed by administrator", "buckets": [] },
                { "name": "Third-Party Models", "description": "Pay-as-you-go", "buckets": [] }
            ]
        }
    });
    assert!(
        !vm2_gemini_admin::usage_probe::is_usage_probe_target(&ws_env, &[], true),
        "workspace team plan with empty buckets must skip periodic agy /usage probe"
    );

    // account_view preserves sanitized usage_groups.
    let projected = vm2_gemini_admin::view::account_view(ws_env.get("account")).expect("view");
    assert_eq!(projected["usage_groups"].as_array().unwrap().len(), 2);
    assert_eq!(projected["usage_groups"][0]["name"], json!("Gemini Models"));
    assert_eq!(projected["usage_groups"][0]["buckets"], json!([]));

    // Normal g1-pro-tier remains a usage_probe target.
    let pro_env = json!({
        "id": "gemini-pro-1",
        "proxy_id": "px-1",
        "auth_state": "authorized",
        "auth_method": "oauth",
        "models": ["gemini-4-neon"],
        "models_discovered": true,
        "account": {
            "state": "ok",
            "plan": "Google AI Pro",
            "plan_id": "g1-pro-tier",
            "quota_groups": [],
            "quotas": []
        }
    });
    assert!(
        vm2_gemini_admin::usage_probe::is_usage_probe_target(&pro_env, &[], true),
        "consumer g1-pro-tier must remain eligible for periodic usage probe"
    );

    // Background::check_accounts skips periodic refresh for confirmed grant_revoked reauth_required.
    let revoked_env = json!({
        "id": "gemini-revoked-1",
        "proxy_id": "px-1",
        "auth_state": "reauth_required",
        "auth_method": "oauth",
        "account": {
            "state": "reauth_required",
            "error_code": "gemini_oauth_required",
            "error_kind": "grant_revoked",
            "checked_at": "2020-01-01T00:00:00Z"
        }
    });
    struct RevokedHost {
        envs: Value,
        calls: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl HostApi for RevokedHost {
        async fn call(&self, op: &str, _payload: Value) -> Result<Value, PanelError> {
            self.calls.lock().push(op.to_owned());
            match op {
                "list" => Ok(json!({
                    "payload_state": "installed",
                    "payload_mode": "legacy_release",
                    "environments": self.envs,
                })),
                other => Err(PanelError::host(&format!("unexpected_op:{other}"), 500)),
            }
        }
    }
    let host = Arc::new(RevokedHost {
        envs: json!([revoked_env]),
        calls: Mutex::new(Vec::new()),
    });
    let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    let bg = vm2_gemini_admin::background::Background {
        panel: Arc::new(GeminiPanel::new(deps)),
    };
    let rep = bg.check_accounts(Duration::ZERO).await;
    assert_eq!(rep["skipped"], json!(1));
    assert_eq!(rep["checked"], json!(0));
    assert_eq!(host.calls.lock().as_slice(), ["list"]);
}
