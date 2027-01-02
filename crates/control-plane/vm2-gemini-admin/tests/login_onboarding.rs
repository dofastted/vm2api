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
    passed: Mutex<bool>,
    health: Mutex<Value>,
    results: Mutex<Vec<Value>>,
}

#[async_trait]
impl SchedulerView for Sched {
    async fn sync_config_now(&self, reason: &str) {
        self.syncs.lock().push(reason.to_owned());
    }
    fn model_result(&self, id: &str, model: &str, result: &Value) {
        assert_eq!(id, ENV);
        self.results.lock().push(result.clone());
        if result["error_code"] == "gemini_proxy_unavailable" {
            assert!(model.is_empty() && result["http_status"].is_null());
            assert_eq!(result["credential_generation"], "generation-1");
            *self.health.lock() = json!({
                "status":"initializing", "runtime_fault":"gemini_proxy_unavailable", "next_probe_at_ms":i64::MAX
            });
            return;
        }
        *self.passed.lock() = result["http_status"] == 200;
    }
    fn quota_group(&self, model: &str) -> Option<String> {
        model.starts_with("gemini-").then(|| "gemini".into())
    }
    fn environment_restriction(&self, _: &str) -> Value {
        let passed = *self.passed.lock();
        let health = self.health.lock();
        if health.is_object() && !passed {
            return json!({"liveNode":{"health_verdict":{"gemini":*health}}});
        }
        json!({"liveNode":{"schedulable":passed,"health_verdict":{"gemini":{"status":if passed {"available"} else {"initializing"}}}}})
    }
    async fn credential_replaced(&self, env_id: &str) {
        self.cleared.lock().push(env_id.to_owned());
    }
}

type StepOutcome = (String, Result<Value, (String, Value)>);

struct FakeHost {
    io_started: tokio::sync::Notify,
    env: Mutex<Value>,
    refreshed: Mutex<Option<Value>>,
    calls: Mutex<Vec<(String, Value)>>,
    io: Mutex<VecDeque<Value>>,
    outcomes: Mutex<VecDeque<StepOutcome>>,
}

impl FakeHost {
    fn new(env: Value) -> Arc<Self> {
        Arc::new(Self {
            io_started: tokio::sync::Notify::new(),
            env: Mutex::new(env),
            refreshed: Mutex::default(),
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
            "list" => {
                Ok(json!({"payload_state":"installed", "environments": [self.env.lock().clone()]}))
            }
            "token-refresh" | "refresh" | "usage-probe" => {
                let after = self
                    .refreshed
                    .lock()
                    .take()
                    .expect("scripted token refresh");
                if after["error_code"] == "gemini_account_ineligible" {
                    return Ok(after);
                }
                *self.env.lock() = after.clone();
                Ok(match op {
                    "refresh" => after,
                    "token-refresh" => json!({"ok":true,"refreshed":true,"environment":after}),
                    _ => json!({"ok":true,"token_refreshed":true,"environment":after}),
                })
            }
            "get" => Ok(self.env.lock().clone()),
            "create" => Err(PanelError::host("gemini_environment_conflict", 409)),
            "delete" => Ok(json!({})),
            "credential-json" => Ok(json!({"auth_method":"api_key","api_key":RETIRED_KEY})),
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
                if step == "smoke_chat" {
                    assert!(payload["model_test"]["ok"].is_boolean());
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

use vm2_gemini_admin::testchat::{LoopbackPost, LoopbackResponse, LoopbackTarget, TestChatModels};
struct Models;
impl TestChatModels for Models {
    fn resolve(
        &self,
        model: &str,
        _: Option<&str>,
        _: bool,
        _: &Value,
        _: &Value,
    ) -> Option<(String, Option<String>)> {
        Some((model.to_owned(), None))
    }
    fn normalize_effort(&self, _: &str) -> Option<String> {
        None
    }
    fn payload(&self, _: &str, prompt: &str, _: Option<&str>, _: bool) -> Value {
        json!({"prompt":prompt})
    }
}
#[async_trait]
impl LoopbackPost for FakeHost {
    async fn post(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        _: String,
    ) -> Result<LoopbackResponse, String> {
        assert!(url.contains(":streamGenerateContent"));
        assert!(headers.contains(&("x-kin-pin-vm".to_owned(), ENV.to_owned())));
        let failed = self
            .outcomes
            .lock()
            .front()
            .is_some_and(|(step, result)| step == "smoke_chat" && result.is_err());
        let (tx, chunks) = tokio::sync::mpsc::channel(1);
        let body = if failed {
            json!({"error":{"code":"gemini_inference_timeout"}})
        } else {
            json!({"candidates":[{"finishReason":"STOP"}]})
        };
        tx.send(Ok(body.to_string().into_bytes())).await.unwrap();
        Ok(LoopbackResponse {
            status: if failed { 504 } else { 200 },
            evidence: None,
            content_type: "application/json".into(),
            chunks,
        })
    }
}

fn panel(host: Arc<FakeHost>, sched: Arc<Sched>) -> Arc<GeminiPanel> {
    let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
    deps.loopback_post = Some(host);
    deps.loopback = Some(LoopbackTarget {
        base_url: "http://localhost".into(),
        api_key: "test".into(),
    });
    deps.test_chat_models = Some(Arc::new(Models));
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

#[tokio::test]
async fn login_ticket_admits_unauthorized_oauth_environment() {
    let host = FakeHost::new(base_env("unverified"));
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let b = bridge(&p, host.clone());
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
        frame["environment"]["google_account_status"],
        json!("initializing"),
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
    assert_eq!(sched.syncs.lock()[0], "gemini_onboarding_started");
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
    let msg = vm2_gemini_admin::terminal::error_message("gemini_proxy_unavailable", "io");
    assert_eq!(msg, "需要绑定可用的 SOCKS5 / HTTP 代理");
}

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
async fn unavailable_proxy_defers_both_model_test_and_onboarding_until_retry() {
    for resume in [false, true] {
        let mut env = base_env("authorized");
        env["credential_generation"] = json!("generation-1");
        env["proxy_id"] = json!("px-missing");
        env["models_discovered"] = json!(!resume);
        env["models"] = json!(["gemini-3-flash"]);
        let host = FakeHost::new(env);
        if resume {
            host.begin_onboarding();
        }
        let sched = Arc::new(Sched::default());
        let bg = vm2_gemini_admin::background::Background {
            panel: panel(host.clone(), sched.clone()),
        };
        bg.check_models().await.unwrap();
        assert_eq!(
            sched.health.lock()["runtime_fault"],
            "gemini_proxy_unavailable"
        );
        assert!(!*sched.passed.lock());
        host.calls.lock().clear();
        bg.check_models().await.unwrap();
        assert_eq!(host.ops(), ["list"]);
        host.env.lock()["proxy_id"] = json!("px-1");
        sched.health.lock()["next_probe_at_ms"] = json!(bg.panel.now());
        bg.check_models().await.unwrap();
        assert!(*sched.passed.lock());
        if resume {
            assert_eq!(host.onboarding()["status"], "completed");
        }
    }

    use credential_health::{
        Channel, HealthState, Source,
        adapters::{Origin, gemini},
        apply, verdict,
    };
    let mut env = base_env("authorized");
    env["credential_generation"] = json!("generation-1");
    env["models_discovered"] = json!(true);
    env["models"] = json!(["gemini-3-flash"]);
    let host = FakeHost::new(env);
    let sched = Arc::new(Sched::default());
    let bg = vm2_gemini_admin::background::Background {
        panel: panel(host.clone(), sched.clone()),
    };
    let channel = Channel::GeminiHost;
    let step = |state, source, observed_at_ms, raw| {
        let origin = Origin {
            channel,
            source,
            observed_at_ms,
        };
        apply(
            state,
            gemini::observe(origin, &serde_json::from_value(raw).unwrap()),
            observed_at_ms,
        )
        .state
    };
    let now = bg.panel.now() as u64;
    let reset = now + 3_600_000;
    let limited = step(
        HealthState::new(channel),
        Source::ModelTest,
        now - 610_000,
        json!({
            "model":"gemini-3-flash", "http_status":429, "retry_at_ms":reset,
            "quota_scope":{"kind":"quota_group","id":"gemini"}
        }),
    );
    let fault = step(
        limited,
        Source::Refresh,
        now - 600_000,
        json!({"error_code":"gemini_proxy_unavailable"}),
    );
    *sched.health.lock() = json!(verdict(&fault, now).gemini.unwrap());
    bg.check_models().await.unwrap();
    assert_eq!(host.ops(), ["list"]);
    let results = sched.results.lock();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["credential_generation"], "generation-1");
    let restored = step(fault, Source::Refresh, now, results[0].clone());
    let health = verdict(&restored, now).gemini.unwrap();
    assert!(health.runtime_fault.is_none() && !health.available());
    assert_eq!(health.status, "restricted");
    assert_eq!(health.next_probe_at_ms, Some(reset));
    assert_eq!(health.last_test.unwrap().http_status, 429);
}

#[tokio::test]
async fn ineligible_refresh_tests_only_when_no_probe_is_planned() {
    for op in ["token-refresh", "refresh"] {
        for waiting in [false, true] {
            let mut env = base_env("authorized");
            env["models"] = json!(["gemini-3-flash"]);
            env["credential_generation"] = json!("old");
            let mut failure = env.clone();
            if op == "token-refresh" {
                env["account"]["checked_at"] = json!("2099-01-01T00:00:00Z");
                env["credential_state"] = json!({"state":"refresh_window","has_refresh":true});
                failure = json!({"ok":false,"refreshed":false});
            }
            failure["error_code"] = json!("gemini_account_ineligible");
            let host = FakeHost::new(env);
            *host.refreshed.lock() = Some(failure);
            let sched = Arc::new(Sched::default());
            if waiting {
                *sched.health.lock() = json!({"status":"restricted","next_probe_at_ms":i64::MAX});
            }
            let bg = vm2_gemini_admin::background::Background {
                panel: panel(host.clone(), sched.clone()),
            };
            bg.check_accounts(Duration::ZERO).await;
            assert_eq!(host.payload_of(op).len(), 1);
            assert_eq!(
                sched.results.lock().len(),
                usize::from(!waiting),
                "{op} waiting={waiting}"
            );
        }
    }
}

#[tokio::test]
async fn token_refresh_respects_probe_windows_until_the_generation_changes() {
    use vm2_gemini_admin::background::{Background, PanelProbeBackend};
    use vm2_gemini_admin::usage_probe::ProbeBackend;

    for op in ["token-refresh", "refresh", "usage-probe"] {
        for (status, changed, expected) in [
            ("restricted", false, false),
            ("available", false, false),
            ("initializing", false, true),
            ("restricted", true, true),
            ("reauth_required", false, true),
        ] {
            if status == "reauth_required" && op != "usage-probe" {
                continue;
            }
            let mut env = base_env("authorized");
            env["models"] = json!(["gemini-3-flash"]);
            env["credential_generation"] = json!("old");
            if op == "token-refresh" {
                env["account"]["checked_at"] = json!("2099-01-01T00:00:00Z");
                env["credential_state"] = json!({"state":"refresh_window","has_refresh":true});
            }
            let host = FakeHost::new(env.clone());
            let mut after = env.clone();
            after["token_refreshed"] = json!(true);
            if changed {
                after["credential_generation"] = json!("new");
            }
            *host.refreshed.lock() = Some(after);
            let sched = Arc::new(Sched::default());
            let mut health = json!({"status":status});
            if matches!(status, "restricted" | "available") {
                health["next_probe_at_ms"] = json!(i64::MAX);
            }
            if status == "available" {
                health["groups"] =
                    json!([{"scope":{"id":"gemini"},"recovery":{"next_probe_at_ms":i64::MAX}}]);
            }
            *sched.health.lock() = health.clone();
            let bg = Background {
                panel: panel(host.clone(), sched.clone()),
            };
            if op == "usage-probe" {
                PanelProbeBackend { bg }
                    .probe_one(&env, 30_000, false)
                    .await
                    .unwrap();
            } else {
                bg.check_accounts(Duration::ZERO).await;
            }
            assert_eq!(host.payload_of(op).len(), 1, "{op}");
            assert_eq!(
                sched.results.lock().len(),
                usize::from(expected),
                "{op} {status}"
            );
            assert_eq!(*sched.passed.lock(), expected, "{op} {status} {changed}");
            if !expected {
                assert!(host.payload_of("get").is_empty());
                assert_eq!(*sched.health.lock(), health);
            }
        }
    }
}

#[tokio::test]
async fn plain_401_model_test_refreshes_the_token_and_reruns() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vm2_gemini_admin::testchat::{ModelTest, TestRuns};

    struct ExpiredOnce(Arc<FakeHost>, AtomicUsize);
    #[async_trait]
    impl LoopbackPost for ExpiredOnce {
        async fn post(
            &self,
            url: &str,
            headers: Vec<(String, String)>,
            body: String,
        ) -> Result<LoopbackResponse, String> {
            let mut res = self.0.post(url, headers, body).await?;
            if self.1.fetch_add(1, Ordering::SeqCst) == 0 {
                res.status = 401;
                res.evidence =
                    Some(json!({"http_status":401,"error_code":"gemini_oauth_required"}));
            }
            Ok(res)
        }
    }

    let host = FakeHost::new(base_env("authorized"));
    *host.refreshed.lock() = Some(base_env("authorized"));
    let sched = Arc::new(Sched::default());
    let post = Arc::new(ExpiredOnce(host.clone(), AtomicUsize::new(0)));
    let runs = Arc::new(TestRuns::new(Arc::new(|| 0)));
    let target = LoopbackTarget {
        base_url: "http://localhost".into(),
        api_key: "test".into(),
    };
    let test = ModelTest {
        credential_generation: None,
        post: post.clone(),
        host: host.clone(),
        scheduler: sched.clone(),
        refresh: Some(json!({"id": ENV})),
        automatic: false,
    };
    let run_id = runs
        .start(
            ENV,
            "gemini-3-flash",
            json!({}),
            &target,
            "run-1".into(),
            test,
        )
        .unwrap();
    let run = runs.wait(ENV, &run_id).await.unwrap();
    assert_eq!(run.state, "completed");
    assert_eq!(host.payload_of("token-refresh").len(), 1);
    assert_eq!(post.1.load(Ordering::SeqCst), 2);
    assert!(*sched.passed.lock());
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
    assert_eq!(data["environment"]["account_health"]["status"], "available");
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
        data["environment"]["google_account_status"],
        json!("initializing")
    );
    assert!(!*sched.passed.lock());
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
            assert!(!*sched.passed.lock());
        } else {
            assert_eq!(ob["status"], "completed");
            assert!(*sched.passed.lock());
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
        assert!(!*sched.passed.lock());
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
async fn crag_host_mount_or_sandbox_error_reports_real_cause_not_seat_unavailable() {
    struct BindFailsWithHostError(&'static str);
    #[async_trait]
    impl vm2_gemini_admin::collab::GeminiSubscriptionApi for BindFailsWithHostError {
        async fn ensure_environment_seat(&self, _env_id: &str, _env: &Value) -> bool {
            false
        }
        async fn ensure_environment_seat_detail(
            &self,
            _env_id: &str,
            _env: &Value,
        ) -> (bool, Option<String>) {
            (false, Some(self.0.to_owned()))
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

    for code in [
        "gemini_crag_host_dir_permission_denied",
        "gemini_crag_host_dir_missing",
        "gemini_sandbox_unavailable",
    ] {
        let mut env = base_env("authorized");
        env["payload_mode"] = json!("crag_subscription");
        env["crag_license"] = json!({
            "valid": false,
            "seat_required": true,
            "status": "unconfigured",
            "code": code,
        });
        let host = FakeHost::new(env);
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.proxy_pool = Some(Arc::new(Pool));
        deps.subscription = Some(Arc::new(BindFailsWithHostError("slot_limit_reached")));
        let p = Arc::new(GeminiPanel::new(deps));
        login_completes(&p, &host).await;
        wait_until(|| host.onboarding()["status"] == json!("failed")).await;
        assert_eq!(
            host.onboarding()["steps"]["init"]["error_code"],
            json!(code)
        );
        let seat = &host.payload_of("onboarding-step")[0]["seat"];
        assert_eq!(seat["bound"], json!(false));
        assert_eq!(seat["error_code"], json!(code));
        assert!(
            seat["error_message"]
                .as_str()
                .is_some_and(|m| !m.is_empty())
        );
    }

    let mut env = base_env("authorized");
    env["payload_mode"] = json!("crag_subscription");
    env["crag_license"] =
        json!({"valid": false, "seat_required": true, "code": "license_required"});
    let host = FakeHost::new(env);
    let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
    deps.proxy_pool = Some(Arc::new(Pool));
    deps.subscription = Some(Arc::new(BindFailsWithHostError(
        "gemini_crag_host_dir_permission_denied",
    )));
    let p = Arc::new(GeminiPanel::new(deps));
    login_completes(&p, &host).await;
    wait_until(|| host.onboarding()["status"] == json!("failed")).await;
    assert_eq!(
        host.onboarding()["steps"]["init"]["error_code"],
        json!("gemini_crag_host_dir_permission_denied")
    );
}

#[tokio::test]
async fn legacy_authorized_environment_waits_for_model_test() {
    let mut env = base_env("authorized");
    env["models"] = json!(["gemini-3-flash"]);
    env["models_discovered"] = json!(true);
    let host = FakeHost::new(env);
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let data = get_onboarding(&p).await;
    assert_eq!(data["onboarding"], Value::Null);
    assert_eq!(data["environment"]["schedulable"], json!(false));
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

    let projected = vm2_gemini_admin::view::account_view(ws_env.get("account")).expect("view");
    assert_eq!(projected["usage_groups"].as_array().unwrap().len(), 2);
    assert_eq!(projected["usage_groups"][0]["name"], json!("Gemini Models"));
    assert_eq!(projected["usage_groups"][0]["buckets"], json!([]));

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

const RETIRED_KEY: &str = "AIzaSyA12345678901234567890abcdef";

async fn panel_call(
    p: &Arc<GeminiPanel>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = PanelRequest::new(method, path);
    if let Some(body) = body {
        req = req.with_body(body.to_string());
    }
    let ans = p.handle(&req).await.expect("gemini route");
    (ans.status, ans.body.unwrap_or(Value::Null))
}

fn assert_retired(answer: &(u16, Value)) {
    assert_eq!(answer.0, 400, "{}", answer.1);
    assert_eq!(answer.1["error"]["code"], "gemini_api_key_retired");
}

#[tokio::test]
async fn api_key_is_refused_by_every_entry_before_the_host_changes() {
    let host = FakeHost::new(base_env("authorized"));
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let envs = "/api/panel/gemini/environments";
    let import = format!("{envs}/{ENV}/import");
    let authorization = format!("{envs}/{ENV}/authorization");
    let sub2api_key =
        json!({"platform":"gemini","type":"apikey","credentials":{"api_key":RETIRED_KEY}});
    let package = |vm: Value, credential: Value| json!({"type":"vm2api-vm-package","version":2,"vm":vm,"credential":credential});
    for (method, path, body) in [
        (
            "POST",
            envs,
            json!({"name":"g","proxy_id":"px-1","auth_method":"api_key","api_key":RETIRED_KEY}),
        ),
        (
            "POST",
            envs,
            json!({"name":"g","proxy_id":"px-1","api_key":RETIRED_KEY}),
        ),
        (
            "POST",
            envs,
            json!({"name":"g","proxy_id":"px-1","raw_json":sub2api_key.to_string()}),
        ),
        (
            "POST",
            import.as_str(),
            json!({"auth_method":"api_key","api_key":RETIRED_KEY}),
        ),
        (
            "POST",
            import.as_str(),
            json!({"raw_json":sub2api_key.to_string()}),
        ),
        (
            "PUT",
            authorization.as_str(),
            json!({"raw_json":sub2api_key.to_string()}),
        ),
        (
            "POST",
            "/api/panel/gemini/package",
            package(
                json!({"name":"g","platform":"gemini","auth_method":"api_key"}),
                json!({"platform":"gemini","auth_method":"api_key","api_key":RETIRED_KEY}),
            ),
        ),
        (
            "POST",
            "/api/panel/gemini/package",
            package(
                json!({"name":"g","platform":"gemini"}),
                json!({"api_key":RETIRED_KEY}),
            ),
        ),
    ] {
        let answer = panel_call(&p, method, path, Some(body.clone())).await;
        assert_eq!(answer.0, 400, "{path} {body} -> {}", answer.1);
        assert_eq!(
            answer.1["error"]["code"], "gemini_api_key_retired",
            "{path} {body}"
        );
    }
    assert!(host.ops().is_empty(), "host was touched: {:?}", host.ops());
}

#[tokio::test]
async fn mixed_account_file_imports_only_the_oauth_account() {
    let host = FakeHost::new(base_env("authorized"));
    let p = panel(host.clone(), Arc::new(Sched::default()));
    let file = json!({"accounts":[
        {"platform":"gemini","type":"apikey","credentials":{"api_key":RETIRED_KEY}},
        {"platform":"gemini","type":"oauth","credentials":{"refresh_token":"1//0mixed-oauth-refresh-token"}},
    ]});
    let (_, body) = panel_call(
        &p,
        "POST",
        "/api/panel/gemini/environments",
        Some(json!({"name":"g","proxy_id":"px-1","raw_json":file.to_string()})),
    )
    .await;
    let created = host.payload_of("create");
    assert_eq!(created.len(), 1, "{body}");
    assert!(
        created[0]["oauth_account"]
            .to_string()
            .contains("1//0mixed-oauth-refresh-token")
    );
    assert!(!created[0].to_string().contains(RETIRED_KEY));
}

#[tokio::test]
async fn existing_api_key_environment_is_listed_exported_and_deleted_but_never_runs() {
    let mut env = base_env("authorized");
    env["auth_method"] = json!("api_key");
    env["models"] = json!(["gemini-3-flash"]);
    env["models_discovered"] = json!(true);
    let host = FakeHost::new(env);
    let sched = Arc::new(Sched::default());
    *sched.passed.lock() = true;
    let p = panel(host.clone(), sched);
    let base = format!("/api/panel/gemini/environments/{ENV}");

    let (status, body) = panel_call(&p, "GET", "/api/panel/gemini", None).await;
    assert_eq!(status, 200, "{body}");
    let view = &body["data"]["environments"][0];
    assert_eq!(view["auth_method"], "api_key");
    assert_eq!(view["schedulable"], false);
    assert_eq!(view["availability_state"], "unavailable");
    assert_eq!(view["unschedulable_reason"], "api_key_retired");

    for (suffix, body) in [
        ("schedulable", json!({"schedulable":true})),
        ("test-chat", json!({"model":"gemini-3-flash","prompt":"hi"})),
    ] {
        let answer = panel_call(&p, "POST", &format!("{base}/{suffix}"), Some(body)).await;
        assert_retired(&answer);
    }

    let (status, body) = panel_call(&p, "GET", &format!("{base}/package"), None).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.to_string().contains(RETIRED_KEY),
        "export keeps the key"
    );
    assert!(host.payload_of("delete").is_empty());

    let (status, body) = panel_call(&p, "DELETE", &base, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(host.payload_of("delete"), [json!({"id":ENV})]);
}

#[tokio::test]
async fn background_skips_quarantined_disabled_and_unschedulable_envs() {
    use vm2_gemini_admin::background::{Background, PanelProbeBackend};
    use vm2_gemini_admin::usage_probe::ProbeBackend;

    {
        let mut env = base_env("authorized");
        env["models"] = json!(["gemini-3-flash"]);
        let host = FakeHost::new(env);
        let sched = Arc::new(Sched::default());
        *sched.health.lock() = json!({
            "status": "reauth_required",
            "credential": "banned"
        });
        let bg = Background {
            panel: panel(host.clone(), sched.clone()),
        };
        let rep = bg.check_accounts(Duration::ZERO).await;
        assert_eq!(rep["skipped"], json!(1));
        assert_eq!(rep["checked"], json!(0));
        assert!(host.payload_of("refresh").is_empty());
        assert!(host.payload_of("token-refresh").is_empty());
    }

    {
        let mut env = base_env("disabled");
        env["models"] = json!(["gemini-3-flash"]);
        let host = FakeHost::new(env);
        let sched = Arc::new(Sched::default());
        let bg = Background {
            panel: panel(host.clone(), sched.clone()),
        };
        let rep = bg.check_accounts(Duration::ZERO).await;
        assert_eq!(rep["skipped"], json!(1));
        assert_eq!(rep["checked"], json!(0));
        assert!(host.payload_of("refresh").is_empty());
    }
    {
        let mut env = base_env("authorized");
        env["models"] = json!(["gemini-3-flash"]);
        let host = FakeHost::new(env);
        let sched = Arc::new(Sched::default());
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.loopback_post = Some(host.clone());
        deps.loopback = Some(LoopbackTarget {
            base_url: "http://localhost".into(),
            api_key: "test".into(),
        });
        deps.test_chat_models = Some(Arc::new(Models));
        deps.proxy_pool = Some(Arc::new(Pool));
        deps.scheduler = sched.clone();
        let _ = deps.prefs.patch(
            ENV,
            &serde_json::Map::from_iter([("schedulable".to_owned(), json!(false))]),
        );
        let p = Arc::new(GeminiPanel::new(deps));
        let bg = Background { panel: p };
        let rep = bg.check_accounts(Duration::ZERO).await;
        assert_eq!(rep["skipped"], json!(1));
        assert_eq!(rep["checked"], json!(0));
        assert!(host.payload_of("refresh").is_empty());
    }

    for case in ["disabled", "unschedulable", "quarantined"] {
        let mut env = base_env(if case == "disabled" {
            "disabled"
        } else {
            "authorized"
        });
        env["runtime_ready"] = json!(false);
        env["models_discovered"] = json!(false);
        let host = FakeHost::new(env);
        let sched = Arc::new(Sched::default());
        if case == "quarantined" {
            *sched.health.lock() = json!({ "status": "reauth_required" });
        }
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.loopback_post = Some(host.clone());
        deps.loopback = Some(LoopbackTarget {
            base_url: "http://localhost".into(),
            api_key: "test".into(),
        });
        deps.test_chat_models = Some(Arc::new(Models));
        deps.proxy_pool = Some(Arc::new(Pool));
        deps.scheduler = sched.clone();
        if case == "unschedulable" {
            let _ = deps.prefs.patch(
                ENV,
                &serde_json::Map::from_iter([("schedulable".to_owned(), json!(false))]),
            );
        }
        let p = Arc::new(GeminiPanel::new(deps));
        let bg = Background { panel: p };
        let rep = bg.warm_environments().await;
        assert_eq!(rep["skipped"], json!(1), "case={case}");
        assert_eq!(rep["warmed"], json!(0), "case={case}");
        assert!(host.payload_of("warm").is_empty(), "case={case}");
    }

    for (case, health) in [
        ("banned", json!({"status": "account_banned"})),
        (
            "revoked",
            json!({"status": "reauth_required", "reason": "oauth_revoked"}),
        ),
        ("disabled", Value::Null),
        ("stopped", json!({"status": "reauth_required"})),
    ] {
        let mut env = base_env(if case == "disabled" {
            "disabled"
        } else {
            "authorized"
        });
        env["models"] = json!(["gemini-3-flash"]);
        let host = FakeHost::new(env.clone());
        let mut after = env.clone();
        after["token_refreshed"] = json!(true);
        *host.refreshed.lock() = Some(after);
        let sched = Arc::new(Sched::default());
        *sched.health.lock() = health;
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.loopback_post = Some(host.clone());
        deps.loopback = Some(LoopbackTarget {
            base_url: "http://localhost".into(),
            api_key: "test".into(),
        });
        deps.test_chat_models = Some(Arc::new(Models));
        deps.proxy_pool = Some(Arc::new(Pool));
        deps.scheduler = sched.clone();
        if case == "stopped" {
            let _ = deps.prefs.patch(
                ENV,
                &serde_json::Map::from_iter([("schedulable".to_owned(), json!(false))]),
            );
        }
        let bg = Background {
            panel: Arc::new(GeminiPanel::new(deps)),
        };
        PanelProbeBackend { bg }
            .probe_one(&env, 30_000, false)
            .await
            .unwrap();
        assert!(
            sched.results.lock().is_empty(),
            "usage-probe must not trigger model test on {case} env"
        );
    }
}

#[tokio::test]
async fn retested_rejections_are_probed_when_due_but_bans_and_stopped_slots_are_not() {
    use credential_health::{
        Channel, HealthState, Source,
        adapters::{Origin, gemini},
        apply, verdict,
    };
    use vm2_gemini_admin::background::{Background, PanelProbeBackend};
    use vm2_gemini_admin::usage_probe::ProbeBackend;

    const HOUR: i64 = 3_600_000;
    for (reason, stopped, tested) in [
        ("VALIDATION_REQUIRED", false, true),
        ("UNSUPPORTED_REGION", false, true),
        ("UNSUPPORTED_CLIENT", false, true),
        ("gemini_account_ineligible", false, true),
        ("TOS_VIOLATION", false, false),
        ("VALIDATION_REQUIRED", true, false),
    ] {
        let mut env = base_env("authorized");
        env["models_discovered"] = json!(true);
        env["models"] = json!(["gemini-3-flash"]);
        env["credential_generation"] = json!("old");
        let host = FakeHost::new(env.clone());
        let sched = Arc::new(Sched::default());
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.loopback_post = Some(host.clone());
        deps.loopback = Some(LoopbackTarget {
            base_url: "http://localhost".into(),
            api_key: "test".into(),
        });
        deps.test_chat_models = Some(Arc::new(Models));
        deps.proxy_pool = Some(Arc::new(Pool));
        deps.scheduler = sched.clone();
        if stopped {
            let _ = deps.prefs.patch(
                ENV,
                &serde_json::Map::from_iter([("schedulable".to_owned(), json!(false))]),
            );
        }
        let bg = Background {
            panel: Arc::new(GeminiPanel::new(deps)),
        };
        let failed = |ago: i64| {
            let at = (bg.panel.now() - ago) as u64;
            let origin = Origin {
                channel: Channel::GeminiHost,
                source: Source::ModelTest,
                observed_at_ms: at,
            };
            let raw =
                json!({"http_status": 403, "upstream_reason": reason, "model": "gemini-3-flash"});
            let observation = gemini::observe(origin, &serde_json::from_value(raw).unwrap());
            let state = apply(HealthState::new(Channel::GeminiHost), observation, at).state;
            json!(verdict(&state, at).gemini.unwrap())
        };

        *sched.health.lock() = failed(HOUR - 60_000);
        bg.check_models().await.unwrap();
        assert!(sched.results.lock().is_empty(), "{reason} before the hour");

        *sched.health.lock() = failed(HOUR);
        bg.check_models().await.unwrap();
        assert_eq!(
            sched.results.lock().len(),
            usize::from(tested),
            "{reason} stopped={stopped} due"
        );
        assert_eq!(*sched.passed.lock(), tested, "{reason} stopped={stopped}");

        *sched.passed.lock() = false;
        sched.results.lock().clear();
        *sched.health.lock() = failed(0);
        let mut after = env.clone();
        after["token_refreshed"] = json!(true);
        after["credential_generation"] = json!("new");
        *host.refreshed.lock() = Some(after);
        PanelProbeBackend { bg }
            .probe_one(&env, 30_000, false)
            .await
            .unwrap();
        assert_eq!(
            sched.results.lock().len(),
            usize::from(tested),
            "{reason} stopped={stopped} new credential"
        );
    }
}

#[tokio::test]
async fn check_models_holds_off_ban_suspected_until_next_probe_then_probes() {
    use vm2_gemini_admin::background::Background;

    struct BanSuspectedSched {
        passed: Mutex<bool>,
        next_probe_at_ms: Mutex<i64>,
        results: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl SchedulerView for BanSuspectedSched {
        async fn sync_config_now(&self, _: &str) {}
        fn model_result(&self, id: &str, _model: &str, result: &Value) {
            assert_eq!(id, ENV);
            self.results.lock().push(result.clone());
            *self.passed.lock() = result["http_status"] == 200;
        }
        fn quota_group(&self, model: &str) -> Option<String> {
            model.starts_with("gemini-").then(|| "gemini".into())
        }
        fn environment_restriction(&self, _: &str) -> Value {
            let passed = *self.passed.lock();
            if passed {
                return json!({
                    "liveNode": {
                        "schedulable": true,
                        "health_verdict": {
                            "quarantined": false,
                            "gemini": { "status": "available" }
                        }
                    }
                });
            }
            json!({
                "liveNode": {
                    "schedulable": false,
                    "health_verdict": {
                        "quarantined": true,
                        "credential": { "suspected_ban": { "until_ms": *self.next_probe_at_ms.lock() } },
                        "gemini": {
                            "status": "ban_suspected",
                            "next_probe_at_ms": *self.next_probe_at_ms.lock()
                        }
                    }
                }
            })
        }
        async fn credential_replaced(&self, _: &str) {}
    }

    let mut env = base_env("authorized");
    env["models_discovered"] = json!(true);
    env["models"] = json!(["gemini-3-flash"]);
    let host = FakeHost::new(env);
    let sched = Arc::new(BanSuspectedSched {
        passed: Mutex::new(false),
        next_probe_at_ms: Mutex::new(i64::MAX),
        results: Mutex::new(Vec::new()),
    });
    let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
    deps.loopback_post = Some(host.clone());
    deps.loopback = Some(LoopbackTarget {
        base_url: "http://localhost".into(),
        api_key: "test".into(),
    });
    deps.test_chat_models = Some(Arc::new(Models));
    deps.proxy_pool = Some(Arc::new(Pool));
    deps.scheduler = sched.clone();
    let bg = Background {
        panel: Arc::new(GeminiPanel::new(deps)),
    };

    *sched.next_probe_at_ms.lock() = bg.panel.now() + 60_000;
    bg.check_models().await.unwrap();
    assert!(
        sched.results.lock().is_empty(),
        "check_models must hold off ban_suspected before next_probe_at_ms"
    );
    assert!(!*sched.passed.lock());

    *sched.next_probe_at_ms.lock() = bg.panel.now();
    bg.check_models().await.unwrap();
    assert_eq!(
        sched.results.lock().len(),
        1,
        "check_models must trigger a recovery probe once due for ban_suspected"
    );
    assert!(*sched.passed.lock());
}

mod enable_seats {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use vm2_gemini_admin::answer::PanelAnswer;

    const OTHER: &str = "gemini-bbbbbbbbbbbbbbbbbbbbbbbb";

    struct Host {
        envs: Mutex<[Value; 2]>,
        proxy: Mutex<Option<Value>>,
        candidates: Mutex<Vec<Value>>,
        limit: AtomicUsize,
        writes: Mutex<Vec<String>>,
        enables: Mutex<Vec<String>>,
        lists: AtomicUsize,
        fail_once: AtomicBool,
        delay_second_list: AtomicBool,
        subnet: AtomicBool,
    }

    impl ProxyPoolView for Host {
        fn proxies(&self, _: Option<&str>) -> Vec<Value> {
            let Some(mut proxy) = self.proxy.lock().clone() else {
                return Vec::new();
            };
            if self.subnet.load(Ordering::SeqCst) {
                proxy["host"] = json!(url::Url::parse(PROXY_URL).unwrap().host_str());
            }
            let mut rows = vec![proxy];
            rows.extend(self.candidates.lock().iter().cloned());
            rows
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            if let Some(row) = self.candidates.lock().iter().find(|r| r["id"] == id) {
                return Some(row.clone());
            }
            if let Some(row) = self.proxy.lock().as_ref()
                && row["id"] == id
                && row["url"].is_string()
            {
                return Some(json!({"url":row["url"]}));
            }
            Pool.with_auth(id)
        }
        fn bind_limit_gemini(&self) -> Option<f64> {
            Some(self.limit.load(Ordering::SeqCst) as f64)
        }
    }

    #[async_trait]
    impl HostApi for Host {
        async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
            if op == "list" {
                let snapshot = json!({"environments": *self.envs.lock()});
                if self.lists.fetch_add(1, Ordering::SeqCst) == 1
                    && self.delay_second_list.load(Ordering::SeqCst)
                {
                    tokio::task::yield_now().await;
                }
                return Ok(snapshot);
            }
            if matches!(op, "create" | "authorize-rt") {
                let proxy = payload["proxy_id"].as_str().unwrap();
                self.writes.lock().push(proxy.to_owned());
                tokio::task::yield_now().await;
                if op == "create" && payload["oauth_account"].is_null() {
                    let mut env = base_env("unverified");
                    env["id"] = json!("gemini-cccccccccccccccccccccccc");
                    env["proxy_id"] = json!(proxy);
                    return Ok(env);
                }
                let index = usize::from(payload["id"] == OTHER);
                let mut envs = self.envs.lock();
                assert_eq!(envs[index]["proxy_id"], proxy);
                envs[index]["auth_state"] = json!("authorized");
                return Ok(envs[index].clone());
            }
            let id = payload["id"].as_str().unwrap();
            let index = match id {
                ENV => 0,
                OTHER => 1,
                _ => panic!("unexpected environment {id}"),
            };
            if op == "get" {
                return Ok(self.envs.lock()[index].clone());
            }
            assert_eq!(op, "enable");
            assert_eq!(payload, json!({"id":id}));
            self.enables.lock().push(id.to_owned());
            tokio::task::yield_now().await;
            if self.fail_once.swap(false, Ordering::SeqCst) {
                return Err(PanelError::host("gemini_environment_conflict", 409));
            }
            let mut envs = self.envs.lock();
            let env = &mut envs[index];
            let already = env["auth_state"] != "disabled";
            env["auth_state"] = json!("authorized");
            Ok(json!({"enabled":true, "already_enabled":already, "environment":env}))
        }
    }

    #[async_trait]
    impl LoopbackPost for Host {
        async fn post(
            &self,
            _: &str,
            _: Vec<(String, String)>,
            _: String,
        ) -> Result<LoopbackResponse, String> {
            assert!(
                self.envs
                    .lock()
                    .iter()
                    .any(|env| env["auth_state"] == "authorized" && env["proxy_id"] == "px-1")
            );
            let (tx, chunks) = tokio::sync::mpsc::channel(1);
            tx.send(Ok(br#"{"candidates":[{"finishReason":"STOP"}]}"#.to_vec()))
                .await
                .unwrap();
            Ok(LoopbackResponse {
                status: 200,
                content_type: "application/json".into(),
                chunks,
                evidence: None,
            })
        }
    }

    fn fixture(a: &str, b: &str) -> (Arc<GeminiPanel>, Arc<Host>) {
        let mut envs = [base_env(a), base_env(b)];
        envs[1]["id"] = json!(OTHER);
        for env in &mut envs {
            env["models"] = json!(["gemini-3-flash"]);
            env["models_discovered"] = json!(true);
        }
        let host = Arc::new(Host {
            envs: Mutex::new(envs),
            proxy: Mutex::new(Some(
                json!({"id":"px-1", "enabled":true, "status":"ok", "bound_vm_ids":["vm-a"]}),
            )),
            enables: Mutex::default(),
            candidates: Mutex::default(),
            limit: AtomicUsize::new(1),
            writes: Mutex::default(),
            lists: AtomicUsize::new(0),
            fail_once: AtomicBool::new(false),
            delay_second_list: AtomicBool::new(false),
            subnet: AtomicBool::new(false),
        });
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(NoMaint));
        deps.proxy_pool = Some(host.clone());
        deps.loopback_post = Some(host.clone());
        deps.loopback = Some(LoopbackTarget {
            base_url: "http://localhost".into(),
            api_key: "test".into(),
        });
        deps.test_chat_models = Some(Arc::new(Models));
        (Arc::new(GeminiPanel::new(deps)), host)
    }

    async fn enable(panel: &Arc<GeminiPanel>, id: &str) -> PanelAnswer {
        let path = format!("/api/panel/gemini/environments/{id}/enable");
        panel
            .handle(&PanelRequest::new("POST", &path))
            .await
            .unwrap()
    }

    async fn restore(panel: &Arc<GeminiPanel>, id: &str, route: &str) -> (u16, Value) {
        panel_call(
            panel,
            if route == "import" { "POST" } else { "PUT" },
            &format!("/api/panel/gemini/environments/{id}/{route}"),
            Some(json!({"refresh_token":"1//0test-refresh-token-for-seat-check"})),
        )
        .await
    }

    fn candidate(id: &str, ip: &str) -> Value {
        json!({"id":id,"enabled":true,"status":"ok","host":ip,"url":format!("socks5h://{ip}:1080")})
    }

    #[tokio::test]
    async fn disabled_restore_checks_capacity_subnet_and_health_before_writing() {
        for route in ["import", "authorization"] {
            for code in [
                "gemini_proxy_seat_taken",
                "gemini_proxy_slash24_conflict",
                "gemini_proxy_unavailable",
            ] {
                let (panel, host) = fixture("disabled", "authorized");
                host.candidates
                    .lock()
                    .push(candidate("px-2", "198.51.100.8"));
                if code == "gemini_proxy_slash24_conflict" {
                    host.subnet.store(true, Ordering::SeqCst);
                    host.envs.lock()[1]["proxy_id"] = json!("px-2");
                } else if code == "gemini_proxy_unavailable" {
                    host.envs.lock()[1]["auth_state"] = json!("disabled");
                    host.proxy.lock().as_mut().unwrap()["status"] = json!("fail");
                }
                let before = host.envs.lock().clone();
                let (status, body) = restore(&panel, ENV, route).await;
                assert_eq!(status, 409, "{route} {code}");
                assert_eq!(body["error"]["code"], code);
                assert!(host.writes.lock().is_empty());
                assert_eq!(*host.envs.lock(), before);
            }
        }
    }

    #[tokio::test]
    async fn disabled_restore_rechecks_proxy_health_after_claiming() {
        for route in ["authorization", "import"] {
            let (panel, host) = fixture("disabled", "disabled");
            host.lists.store(1, Ordering::SeqCst);
            host.delay_second_list.store(true, Ordering::SeqCst);
            let mut restoring = std::pin::pin!(restore(&panel, ENV, route));
            assert!(futures_util::poll!(&mut restoring).is_pending());
            host.proxy.lock().as_mut().unwrap()["status"] = json!("fail");
            let (status, body) = restoring.await;
            assert_eq!(status, 409, "{route}");
            assert_eq!(body["error"]["code"], "gemini_proxy_unavailable");
            assert!(host.writes.lock().is_empty());
            assert_eq!(host.envs.lock()[0]["auth_state"], "disabled");
        }
    }

    #[tokio::test]
    async fn active_refresh_keeps_the_existing_binding() {
        for route in ["import", "authorization"] {
            let (panel, host) = fixture("authorized", "authorized");
            host.proxy.lock().as_mut().unwrap()["status"] = json!("fail");
            assert_eq!(restore(&panel, ENV, route).await.0, 200);
            assert_eq!(*host.writes.lock(), ["px-1"]);
            assert_eq!(host.lists.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn concurrent_import_and_reauthorization_share_the_last_seat() {
        let (panel, host) = fixture("disabled", "disabled");
        let (a, b) = tokio::join!(biased; restore(&panel, ENV, "import"), restore(&panel, OTHER, "authorization"));
        assert_eq!((a.0, b.0), (200, 409));
        assert_eq!(b.1["error"]["code"], "gemini_proxy_seat_taken");
        assert_eq!(*host.writes.lock(), ["px-1"]);
        assert_eq!(host.envs.lock()[0]["auth_state"], "authorized");
        assert_eq!(host.envs.lock()[1]["auth_state"], "disabled");
    }

    async fn auto_create(panel: &Arc<GeminiPanel>) -> (u16, Value) {
        panel_call(
            panel,
            "POST",
            "/api/panel/gemini/environments",
            Some(json!({"name":"new","auto_allocate_proxy":true})),
        )
        .await
    }

    #[tokio::test]
    async fn auto_pick_skips_active_subnet_only_for_single_seat_proxies() {
        for limit in [1, 2] {
            let (panel, host) = fixture("authorized", "disabled");
            host.subnet.store(true, Ordering::SeqCst);
            host.limit.store(limit, Ordering::SeqCst);
            *host.candidates.lock() = vec![
                candidate("px-2", "198.51.100.8"),
                candidate("px-3", "192.0.2.1"),
            ];
            assert_eq!(auto_create(&panel).await.0, 200);
            assert_eq!(
                *host.writes.lock(),
                [if limit == 1 { "px-3" } else { "px-2" }]
            );
        }
    }

    #[tokio::test]
    async fn auto_pick_refuses_the_last_candidate_on_a_pending_subnet() {
        let (panel, host) = fixture("disabled", "disabled");
        host.subnet.store(true, Ordering::SeqCst);
        host.candidates
            .lock()
            .push(candidate("px-2", "198.51.100.8"));
        let mut enabling = std::pin::pin!(enable(&panel, ENV));
        assert!(futures_util::poll!(&mut enabling).is_pending());
        assert_eq!(*host.enables.lock(), [ENV]);
        host.subnet.store(false, Ordering::SeqCst);
        let (status, body) = auto_create(&panel).await;
        assert_eq!(status, 409);
        assert_eq!(body["error"]["code"], "gemini_no_unique_proxy");
        assert!(host.writes.lock().is_empty());
        assert_eq!(enabling.await.status, 200);
    }

    #[tokio::test]
    async fn enable_keeps_a_failed_probe_but_new_bindings_still_refuse_it() {
        let (panel, host) = fixture("disabled", "disabled");
        host.proxy.lock().as_mut().unwrap()["status"] = json!("fail");
        let req = PanelRequest::new("POST", "/api/panel/gemini/environments")
            .with_body(r#"{"name":"new","proxy_id":"px-1"}"#);
        let refused = panel.handle(&req).await.unwrap();
        assert_eq!(refused.status, 409);
        assert_eq!(
            refused.body.unwrap()["error"]["code"],
            "gemini_proxy_unavailable"
        );
        let answer = enable(&panel, ENV).await;
        assert_eq!(answer.status, 200);
        assert_eq!(*host.enables.lock(), [ENV]);
        assert_eq!(host.envs.lock()[0]["proxy_id"], "px-1");
        assert_eq!(host.envs.lock()[0]["auth_state"], "authorized");
        let full = enable(&panel, OTHER).await;
        assert_eq!(
            full.body.unwrap()["error"]["code"],
            "gemini_proxy_seat_taken"
        );
        assert_eq!(*host.enables.lock(), [ENV]);
    }

    #[tokio::test]
    async fn enable_refuses_an_invalid_exit_without_touching_the_existing_reference() {
        for proxy in [
            None,
            Some(json!({"id":"px-1","enabled":false,"status":"ok"})),
            Some(json!({"id":"px-1","enabled":true,"status":"dead"})),
            Some(
                json!({"id":"px-1","enabled":true,"status":"fail","blocked_reason":"ipv6_disabled"}),
            ),
            Some(
                json!({"id":"px-1","enabled":true,"status":"fail","url":"socks5://[2001:db8::1]:1080"}),
            ),
            Some(json!({"id":"px-1","enabled":true,"status":"ok","owner_user_id":"other"})),
            Some(json!({"id":"px-local","enabled":true,"kind":"local","status":"ok","url":""})),
            Some(
                json!({"id":"px-local-node","enabled":true,"kind":"local","status":"ok","url":"socks5://relay.example.org:1080"}),
            ),
        ] {
            let (panel, host) = fixture("disabled", "disabled");
            if let Some(row) = &proxy {
                host.envs.lock()[0]["proxy_id"] = row["id"].clone();
            }
            *host.proxy.lock() = proxy;
            let before = host.envs.lock().clone();
            let answer = enable(&panel, ENV).await;
            assert_eq!(answer.status, 409);
            assert_eq!(
                answer.body.unwrap()["error"]["code"],
                "gemini_proxy_unavailable"
            );
            assert!(host.enables.lock().is_empty());
            assert_eq!(*host.envs.lock(), before);
        }
    }

    #[tokio::test]
    async fn full_proxy_keeps_both_environments_unchanged() {
        let (panel, host) = fixture("disabled", "authorized");
        let before = host.envs.lock().clone();
        let answer = enable(&panel, ENV).await;
        assert_eq!(answer.status, 409);
        let error = &answer.body.unwrap()["error"];
        assert_eq!(error["code"], "gemini_proxy_seat_taken");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("已满") && message.contains("换"));
        assert!(host.enables.lock().is_empty());
        assert_eq!(*host.envs.lock(), before);
    }

    #[tokio::test]
    async fn subnet_exclusivity_keeps_its_existing_error_code() {
        let (panel, host) = fixture("disabled", "authorized");
        host.subnet.store(true, Ordering::SeqCst);
        let answer = enable(&panel, ENV).await;
        assert_eq!(answer.status, 409);
        let error = &answer.body.unwrap()["error"];
        assert_eq!(error["code"], "gemini_proxy_slash24_conflict");
        assert!(error["message"].as_str().unwrap().contains("腾出名额"));
        assert!(host.enables.lock().is_empty());
    }

    #[tokio::test]
    async fn free_gemini_seat_is_independent_of_vm_occupancy() {
        let (panel, host) = fixture("disabled", "disabled");
        let answer = enable(&panel, ENV).await;
        assert_eq!(answer.status, 200, "{:?}", answer.body);
        assert_eq!(answer.body.unwrap()["data"]["already_enabled"], false);
        assert_eq!(host.envs.lock()[0]["proxy_id"], "px-1");
        assert_eq!(host.envs.lock()[0]["auth_state"], "authorized");
    }

    #[tokio::test]
    async fn already_enabled_over_limit_does_not_reclaim() {
        let (panel, host) = fixture("authorized", "authorized");
        let before = host.envs.lock().clone();
        let answer = enable(&panel, ENV).await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body.unwrap()["data"]["already_enabled"], true);
        assert_eq!(*host.envs.lock(), before);
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unbound_environment_does_not_claim_or_rebind() {
        let (panel, host) = fixture("disabled", "disabled");
        host.envs.lock()[0]["proxy_id"] = Value::Null;
        let answer = enable(&panel, ENV).await;
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
        assert_eq!(host.envs.lock()[0]["auth_state"], "authorized");
        assert!(host.envs.lock()[0]["proxy_id"].is_null());
        assert_eq!(answer.status, 200, "{:?}", answer.body);
        let env = &answer.body.unwrap()["data"]["environment"];
        assert_eq!(env["proxy_ready"], false);
        assert_eq!(env["schedulable"], false);
        let detail = PanelRequest::new("GET", &format!("/api/panel/gemini/environments/{ENV}"));
        assert_eq!(panel.handle(&detail).await.unwrap().status, 200);
        assert_eq!(enable(&panel, ENV).await.status, 200);
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_enables_share_the_last_seat() {
        check_race(false).await;
    }

    #[tokio::test]
    async fn in_flight_enable_reserves_against_a_concurrent_proxy_bind() {
        let (panel, host) = fixture("disabled", "disabled");
        host.envs.lock()[1]["proxy_id"] = Value::Null;
        let mut enabling = std::pin::pin!(enable(&panel, ENV));
        assert!(futures_util::poll!(&mut enabling).is_pending());
        assert_eq!(*host.enables.lock(), [ENV]);
        assert_eq!(host.envs.lock()[0]["auth_state"], "disabled");
        let path = format!("/api/panel/gemini/environments/{OTHER}/proxy");
        let bind = PanelRequest::new("PUT", &path).with_body(r#"{"proxy_id":"px-1"}"#);
        let answer = panel.handle(&bind).await.unwrap();
        assert_eq!(answer.status, 409);
        assert_eq!(
            answer.body.unwrap()["error"]["code"],
            "gemini_proxy_seat_taken"
        );
        assert_eq!(enabling.await.status, 200);
    }

    #[tokio::test]
    async fn late_inventory_response_cannot_double_spend_the_last_seat() {
        check_race(true).await;
    }

    async fn check_race(delay: bool) {
        let (panel, host) = fixture("disabled", "disabled");
        host.delay_second_list.store(delay, Ordering::SeqCst);
        let (a, b) = tokio::join!(biased; enable(&panel, ENV), enable(&panel, OTHER));
        assert_eq!((a.status, b.status), (200, 409));
        assert_eq!(b.body.unwrap()["error"]["code"], "gemini_proxy_seat_taken");
        assert_eq!(*host.enables.lock(), [ENV]);
        let envs = host.envs.lock();
        assert_eq!(envs[0]["auth_state"], "authorized");
        assert_eq!(envs[1]["auth_state"], "disabled");
        assert!(envs.iter().all(|e| e["proxy_id"] == "px-1"));
    }

    #[tokio::test]
    async fn host_enable_failure_frees_the_claim_for_another_environment() {
        let (panel, host) = fixture("disabled", "disabled");
        host.fail_once.store(true, Ordering::SeqCst);
        let failed = enable(&panel, ENV).await;
        assert_eq!(failed.status, 409);
        assert_eq!(
            failed.body.unwrap()["error"]["code"],
            "gemini_environment_conflict"
        );
        assert_eq!(host.envs.lock()[0]["auth_state"], "disabled");
        assert_eq!(enable(&panel, OTHER).await.status, 200);
        assert_eq!(*host.enables.lock(), [ENV, OTHER]);
        assert_eq!(host.envs.lock()[1]["auth_state"], "authorized");
    }
}
