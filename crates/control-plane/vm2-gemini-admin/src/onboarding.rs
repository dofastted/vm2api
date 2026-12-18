//! Post-login onboarding of a Gemini OAuth environment: `token_exchange` (the host commits the
//! login terminal) → `init` (account initialization through the bound proxy, CRAG seat) →
//! `probe_models` (`agy models` in the sandbox) → `smoke_chat` (one real turn on the
//! environment's own native session). The host persists the state (`onboarding` in the
//! environment record, no secrets) and runs each step; this module drives the steps in order,
//! one at a time per environment, binds a CRAG seat for `init`, and, once `smoke_chat` passed,
//! releases the environment to the scheduler.
//!
//! Gate: an environment whose `onboarding.status` is not `completed` is unschedulable
//! ([`gate`]); one without an `onboarding` object (authorized before this existed) is not gated.
//! The smoke turn goes straight to the host (not through the gateway loopback), so it is not
//! subject to the scheduler gate it is meant to lift.

use crate::answer::{PanelAnswer, fail, obj, ok};
use crate::envview::ProxyForOpts;
use crate::error::PanelError;
use crate::panel::GeminiPanel;
use crate::panel::envs::ToEnvOpts;
use crate::request::PanelRequest;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, Weak};

pub const STEPS: &[&str] = &["token_exchange", "init", "probe_models", "smoke_chat"];
const RUNNABLE: &[&str] = &["init", "probe_models", "smoke_chat"];
const STATUSES: &[&str] = &["pending", "running", "completed", "failed"];

/// The onboarding gate of a host environment value (`None` = schedulable as far as onboarding
/// goes). Mirrors `vm2_schedcfg::gemini_envs::onboarding_gate`.
pub fn gate(env: &Value) -> Option<&'static str> {
    let ob = env.get("onboarding").filter(|o| o.is_object())?;
    match ob.get("status").and_then(Value::as_str) {
        Some("completed") => None,
        Some("failed") => Some("onboarding_failed"),
        _ => Some("onboarding_in_progress"),
    }
}

fn str_or_null(v: Option<&Value>, max: usize) -> Value {
    match v.and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Value::from(crate::jsv::slice16(&redact(s), max)),
        _ => Value::Null,
    }
}

/// Removes anything that looks like a credential from a free-text field.
pub fn redact(text: &str) -> String {
    static SECRET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)bearer\s+\S+|(?:ya29\.|1//|4/0|AIza|eyJ[\w-]+\.)[^\s"'<>]*|postgres(?:ql)?://[^\s"'<>]+|[a-z][a-z0-9+.-]*://[^\s/"'<>]*@[^\s"'<>]*|(?:code|access[_-]?token|refresh[_-]?token|id[_-]?token|client_secret|password)[\\"']*\s*[:=]\s*.*|(?s:.*(?:%[a-f0-9]{2}|\\u[a-f0-9]{4}).*)"#,
        )
        .expect("secret regex")
    });
    SECRET
        .replace_all(&text.replace(r"\/", "/"), "[redacted]")
        .into_owned()
}

fn text_or_null(v: Option<&Value>, max: usize) -> Value {
    match v.and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Value::from(crate::jsv::slice16(&redact(s), max)),
        _ => Value::Null,
    }
}

fn safe_code(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str) {
        Some(s)
            if !s.is_empty()
                && s.len() <= 80
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit()) =>
        {
            Value::from(s)
        }
        _ => Value::Null,
    }
}

/// The client view of a host `onboarding` object: known fields only, URLs re-validated,
/// free text redacted (`None` = no onboarding object).
pub fn sanitized(raw: Option<&Value>) -> Option<Value> {
    let raw = raw.filter(|o| o.is_object())?;
    let mut steps = Map::new();
    for name in STEPS {
        let s = raw
            .get("steps")
            .and_then(|s| s.get(*name))
            .filter(|s| s.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let mut m = Map::new();
        let status = s
            .get("status")
            .and_then(Value::as_str)
            .filter(|v| STATUSES.contains(v))
            .unwrap_or("pending");
        m.insert("status".into(), Value::from(status));
        m.insert("started_at".into(), str_or_null(s.get("started_at"), 40));
        m.insert("finished_at".into(), str_or_null(s.get("finished_at"), 40));
        m.insert("error_code".into(), safe_code(s.get("error_code")));
        m.insert(
            "error_message".into(),
            text_or_null(s.get("error_message"), 300),
        );
        m.insert(
            "upstream_reason".into(),
            safe_reason(s.get("upstream_reason")),
        );
        m.insert(
            "validation_url".into(),
            crate::prefs::safe_google_validation_url(s.get("validation_url"))
                .map_or(Value::Null, Value::from),
        );
        m.insert(
            "appeal_url".into(),
            crate::prefs::safe_google_appeal_url(s.get("appeal_url"))
                .map_or(Value::Null, Value::from),
        );
        match *name {
            "init" => {
                for k in ["email", "plan", "plan_id", "project_id"] {
                    if s.get(k).is_some() {
                        m.insert(k.into(), text_or_null(s.get(k), 254));
                    }
                }
                if let Some(b) = s.get("seat_bound").and_then(Value::as_bool) {
                    m.insert("seat_bound".into(), Value::Bool(b));
                }
            }
            "probe_models" => {
                if let Some(n) = s.get("models_count").and_then(Value::as_u64) {
                    m.insert("models_count".into(), Value::from(n));
                }
                if let Some(list) = s.get("models_sample").and_then(Value::as_array) {
                    let sample: Vec<Value> = list
                        .iter()
                        .filter_map(|v| {
                            crate::view::model_name(Some(v)).map(|s| Value::from(redact(&s)))
                        })
                        .take(8)
                        .collect();
                    m.insert("models_sample".into(), Value::Array(sample));
                }
            }
            "smoke_chat" => {
                if let Some(model) = crate::view::model_name(s.get("model")) {
                    m.insert("model".into(), Value::from(redact(&model)));
                }
                if s.get("reply_preview").is_some() {
                    m.insert(
                        "reply_preview".into(),
                        text_or_null(s.get("reply_preview"), 200),
                    );
                }
                if let Some(u) = s.get("usage").and_then(Value::as_object) {
                    let mut usage = Map::new();
                    for k in [
                        "input_tokens",
                        "output_tokens",
                        "cache_read_tokens",
                        "total_tokens",
                    ] {
                        if let Some(n) = u.get(k).and_then(Value::as_u64) {
                            usage.insert(k.into(), Value::from(n));
                        }
                    }
                    m.insert("usage".into(), Value::Object(usage));
                }
                if let Some(n) = s.get("latency_ms").and_then(Value::as_u64) {
                    m.insert("latency_ms".into(), Value::from(n));
                }
            }
            _ => {}
        }
        steps.insert((*name).into(), Value::Object(m));
    }
    let status = raw
        .get("status")
        .and_then(Value::as_str)
        .filter(|v| STATUSES.contains(v))
        .unwrap_or("pending");
    let current = raw
        .get("current_step")
        .and_then(Value::as_str)
        .filter(|v| STEPS.contains(v))
        .map_or(Value::Null, Value::from);
    let mut m = Map::new();
    if let Some(run) = raw
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        m.insert("run_id".into(), Value::from(run));
    }
    m.insert("status".into(), Value::from(status));
    m.insert("current_step".into(), current);
    m.insert("started_at".into(), str_or_null(raw.get("started_at"), 40));
    m.insert("updated_at".into(), str_or_null(raw.get("updated_at"), 40));
    m.insert(
        "completed_at".into(),
        str_or_null(raw.get("completed_at"), 40),
    );
    m.insert("steps".into(), Value::Object(steps));
    Some(Value::Object(m))
}

fn safe_reason(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str) {
        Some(s)
            if !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit()) =>
        {
            Value::from(s)
        }
        _ => Value::Null,
    }
}

fn id_payload(id: &str) -> Value {
    obj([("id", Value::from(id))])
}

/// Per-environment single runner (no re-entry).
#[derive(Default)]
pub struct OnboardingRuns {
    running: Mutex<HashSet<String>>,
}

impl OnboardingRuns {
    fn claim(self: &Arc<Self>, id: &str) -> Option<Claim> {
        self.running.lock().insert(id.to_owned()).then(|| Claim {
            runs: Arc::clone(self),
            id: id.to_owned(),
        })
    }

    fn release(&self, id: &str) {
        self.running.lock().remove(id);
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.running.lock().contains(id)
    }
}

/// What `on_login_complete` / retry start in the background.
struct Claim {
    runs: Arc<OnboardingRuns>,
    id: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.runs.release(&self.id);
    }
}

impl GeminiPanel {
    /// The bound proxy of an environment with the digest the host verifies (fail-closed: no
    /// proxy -> `gemini_proxy_unavailable`, never a direct connection).
    fn onboarding_target(&self, raw: &Value, id: &str) -> Result<Map<String, Value>, PanelError> {
        let proxy_id = raw
            .get("proxy_id")
            .and_then(Value::as_str)
            .filter(|p| crate::panel::valid_id(p))
            .ok_or_else(|| PanelError::host("gemini_proxy_unavailable", 409))?;
        let owner = crate::inventory::normalize_owner_id(self.env_owner_of(id).as_deref());
        let mut target = self.bound_proxy(
            proxy_id,
            ProxyForOpts {
                owner: owner.as_deref(),
                ..ProxyForOpts::default()
            },
        )?;
        let url = target
            .get("proxy_url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| PanelError::host("gemini_proxy_unavailable", 409))?;
        target.insert(
            "proxy_sha256".into(),
            Value::from(crate::terminal::proxy_sha256(&url)),
        );
        target.insert("id".into(), Value::from(id));
        Ok(target)
    }

    /// The `onboarding-step` seat precondition of `init` in `crag_subscription` mode: an
    /// already-valid license needs nothing; otherwise a seat is bound or `init` fails with
    /// `gemini_onboarding_seat_unavailable` (the credential stays).
    async fn init_seat(&self, id: &str, env: &Value) -> Option<Value> {
        let crag = env.get("payload_mode").and_then(Value::as_str) == Some("crag_subscription")
            || env.get("crag_license").and_then(|l| l.get("seat_required"))
                == Some(&Value::Bool(true));
        if !crag {
            return None;
        }
        if let Some(sub) = &self.deps.subscription
            && (env.get("crag_license").and_then(|l| l.get("valid")) == Some(&Value::Bool(true))
                || sub.ensure_environment_seat(id, env).await)
        {
            return Some(obj([("bound", Value::Bool(true))]));
        }
        Some(obj([
            ("bound", Value::Bool(false)),
            (
                "error_code",
                Value::from("gemini_onboarding_seat_unavailable"),
            ),
            (
                "error_message",
                Value::from("CRAG 订阅没有可用名额或名额绑定失败；绑定名额后可从「初始化」重试"),
            ),
        ]))
    }

    /// Runs the remaining steps in order. Returns the final host answer
    /// (`{ onboarding, environment }`) or the error that stopped the run.
    async fn drive_onboarding(&self, id: &str) -> Result<Value, PanelError> {
        let mut last = self
            .deps
            .host
            .call("onboarding-get", id_payload(id))
            .await?;
        for _ in 0..RUNNABLE.len() {
            let ob = last.get("onboarding").cloned().unwrap_or(Value::Null);
            let status = ob.get("status").and_then(Value::as_str);
            let Some(step) = ob
                .get("current_step")
                .and_then(Value::as_str)
                .filter(|s| RUNNABLE.contains(s))
            else {
                break;
            };
            if !matches!(status, Some("pending")) {
                break;
            }
            let raw = self.deps.host.call("get", id_payload(id)).await;
            // The host's read-only snapshot still identifies the bound proxy if the
            // license read failed. Persist a failed init rather than skipping the seat.
            let env = match &raw {
                Ok(env) => env,
                Err(_) if step == "init" => &last["environment"],
                Err(e) => return Err(PanelError::host(e.code(), 503)),
            };
            let mut payload = self.onboarding_target(env, id)?;
            if let Some(run) = ob.get("run_id") {
                payload.insert("run_id".into(), run.clone());
            }
            payload.insert("step".into(), Value::from(step));
            if step == "init" {
                let seat = if raw.is_err() || env["payload_mode"].as_str().is_none() {
                    Some(obj([
                        ("bound", Value::Bool(false)),
                        (
                            "error_code",
                            Value::from("gemini_onboarding_seat_unavailable"),
                        ),
                    ]))
                } else {
                    self.init_seat(id, env).await
                };
                if let Some(seat) = seat {
                    payload.insert("seat".into(), seat);
                }
            }
            last = self
                .deps
                .host
                .call("onboarding-step", Value::Object(payload))
                .await?;
            let after = last.get("onboarding").cloned().unwrap_or(Value::Null);
            match after.get("status").and_then(Value::as_str) {
                Some("completed") => {
                    self.release_onboarded(id).await;
                    break;
                }
                Some("pending") => {
                    if step == "probe_models"
                        && let Some(env) = last.get("environment")
                    {
                        self.deps.catalog_sync.sync_discovered_models(env);
                    }
                }
                _ => break,
            }
        }
        Ok(last)
    }

    /// Lifts the gate: cancels a pending auto-stop, clears `unschedulable`, re-syncs the slot,
    /// the model catalog and the scheduler (routes.mjs `setOnLoginComplete` body).
    async fn release_onboarded(&self, id: &str) {
        let Ok(env) = self.deps.host.call("get", id_payload(id)).await else {
            return;
        };
        if env["onboarding"]["status"] != "completed" || env["auth_state"] != "authorized" {
            return;
        }
        let owner = self.env_owner_of(id);
        let email = crate::view::gemini_email_of(&env);
        crate::reconcile::cancel_pending_auto_stop(
            &self.reconcile_ctx(),
            id,
            "onboarding",
            "onboarding_completed",
            email.as_deref(),
            owner.clone(),
            true,
        );
        self.deps.prefs.clear_unschedulable(id);
        let mut opts = Map::new();
        opts.insert("loaded".into(), Value::Bool(true));
        opts.insert("ownerUserId".into(), owner.map_or(Value::Null, Value::from));
        opts.insert("loadSource".into(), Value::from("gemini_oauth_terminal"));
        opts.insert("actor".into(), Value::from("onboarding"));
        self.deps
            .slot_sync
            .sync_slot_and_lifecycle(&env, &Value::Object(opts));
        self.deps.catalog_sync.sync_discovered_models(&env);
        let sched = self.deps.scheduler.clone();
        sched.credential_replaced(id).await;
        sched.invalidate_catalog_cache();
        self.invalidate_inventory_cache(Some(id));
        sched.sync_config_now("gemini_onboarding_complete").await;
    }

    /// Starts the driver in the background unless one already runs for `id`.
    fn spawn_onboarding(self: &Arc<Self>, claim: Claim) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let id = claim.id.clone();
            if let Err(e) = me.drive_onboarding(&id).await {
                tracing::warn!(env = %id, code = %redact(e.code()), "[gemini] onboarding stopped");
            }
            me.invalidate_inventory_cache(Some(&id));
            let sched = me.deps.scheduler.clone();
            sched.invalidate_catalog_cache();
            sched.sync_config_now("gemini_onboarding").await;
            drop(claim);
        });
    }

    async fn sync_gate(&self, id: &str) {
        self.invalidate_inventory_cache(Some(id));
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps
            .scheduler
            .sync_config_now("gemini_onboarding_gated")
            .await;
    }

    /// `GET /environments/:id/onboarding`.
    pub(crate) async fn onboarding_status(&self, id: &str) -> Result<PanelAnswer, PanelError> {
        let raw = self
            .deps
            .host
            .call("onboarding-get", id_payload(id))
            .await?;
        let env = raw.get("environment").cloned().unwrap_or(Value::Null);
        let view = self.to_env_view(
            &env,
            ToEnvOpts {
                id: Some(id),
                ..ToEnvOpts::default()
            },
        )?;
        let mut m = Map::new();
        m.insert("environment".into(), view);
        m.insert(
            "onboarding".into(),
            sanitized(raw.get("onboarding")).unwrap_or(Value::Null),
        );
        m.insert(
            "running".into(),
            Value::Bool(self.onboarding.is_running(id) || raw["running"] == true),
        );
        Ok(ok(Value::Object(m)))
    }

    /// `POST /environments/:id/onboarding/retry` `{ from_failed? }`.
    pub(crate) async fn onboarding_retry(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let body = req.read_body(1024)?;
        let from_failed = match body.get("from_failed") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Ok(fail(400, "invalid_request", "from_failed 必须为布尔值"));
            }
        };
        let claim = self
            .onboarding
            .claim(id)
            .ok_or_else(|| PanelError::host("gemini_operation_busy", 409))?;
        let raw = self.deps.host.call("get", id_payload(id)).await?;
        let mut payload = self.onboarding_target(&raw, id)?;
        payload.insert("from_failed".into(), Value::Bool(from_failed));
        let reset = self
            .deps
            .host
            .call("onboarding-reset", Value::Object(payload))
            .await?;
        let status = reset
            .get("onboarding")
            .and_then(|o| o.get("status"))
            .and_then(Value::as_str);
        let started = if status == Some("completed") {
            // A reset with no remaining steps merely echoes the old completion.
            // Only a completed onboarding-step can release credential restrictions.
            false
        } else {
            self.sync_gate(id).await;
            self.spawn_onboarding(claim);
            true
        };
        let env = reset.get("environment").cloned().unwrap_or(Value::Null);
        let view = self.to_env_view(
            &env,
            ToEnvOpts {
                id: Some(id),
                ..ToEnvOpts::default()
            },
        )?;
        let mut m = Map::new();
        m.insert("started".into(), Value::Bool(started));
        m.insert(
            "onboarding".into(),
            sanitized(reset.get("onboarding")).unwrap_or(Value::Null),
        );
        m.insert("environment".into(), view);
        Ok(ok(Value::Object(m)))
    }
}

/// The terminal's `setOnLoginComplete` hook: starts the onboarding (it does not release the
/// environment), syncs the slot so the panel sees the new credential, and answers the view.
pub struct PanelLoginComplete(pub Weak<GeminiPanel>);

#[async_trait]
impl crate::terminal::LoginComplete for PanelLoginComplete {
    async fn on_login_start(&self, id: &str) {
        if let Some(panel) = self.0.upgrade() {
            panel.sync_gate(id).await;
        }
    }

    async fn on_login_complete(&self, id: &str, committed: Option<Value>) -> Option<Value> {
        let panel = self.0.upgrade()?;
        if let Some(claim) = panel.onboarding.claim(id) {
            panel.spawn_onboarding(claim);
        }
        let env = match committed {
            Some(e) => e,
            None => panel.deps.host.call("get", id_payload(id)).await.ok()?,
        };
        panel.invalidate_inventory_cache(Some(id));
        let sched = panel.deps.scheduler.clone();
        sched.invalidate_catalog_cache();
        sched.sync_config_now("gemini_reauthorize").await;
        panel
            .to_env_view(
                &env,
                ToEnvOpts {
                    id: Some(id),
                    ..ToEnvOpts::default()
                },
            )
            .ok()
    }
}
