//! Panel test chat (routes.mjs:2785-3180, :3376-3458, :6086-6110, :6299-6373): a run goes through
//! the gateway's own public Gemini entry (`/v1beta/models/<model>:streamGenerateContent?alt=sse`
//! on the loopback, master key, pinned to the environment), the panel polls its state.
//!
//! Model resolution (`resolveUpstreamModel` + model policy, G2) and the request payload
//! (`buildGeminiLoopbackPayload` with `buildThinkingConfig`, G2) are a port
//! ([`TestChatModels`]); the HTTP round trip to the loopback is [`LoopbackPost`]. The SSE parsing
//! and the run state machine are here.

use crate::jsv::{trim, truthy};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const PANEL_TEST_RUN_TTL_MS: i64 = 10 * 60 * 1000;
pub const PANEL_TEST_RUN_TIMEOUT_MS: u64 = 180 * 1000;
pub const PANEL_TEST_RUN_MAX_TEXT_BYTES: usize = 1024 * 1024;

/// `mapPublicErrorToRunCode(rawCode, status)`.
pub fn map_public_error(raw: &str, status: i64) -> &'static str {
    let code = trim(raw);
    if let Some((c, _, _)) = crate::run_errors::RUN_ERRORS
        .iter()
        .find(|(c, _, _)| *c == code)
    {
        return c;
    }
    match code {
        "upstream_rate_limit" | "gemini_pool_overloaded" => return "gemini_quota_exhausted",
        _ if status == 429 => return "gemini_quota_exhausted",
        _ => {}
    }
    if code == "upstream_auth" || status == 401 {
        return "gemini_oauth_required";
    }
    if code == "upstream_timeout" || status == 504 || status == 408 {
        return "gemini_inference_timeout";
    }
    if code == "upstream_empty_stream" {
        return "gemini_inference_invalid_output";
    }
    if matches!(code, "slot_busy" | "node_busy" | "pinned_node_unavailable") {
        return "gemini_operation_busy";
    }
    if code == "kernel_unavailable" {
        return "gemini_native_worker_unavailable";
    }
    if code == "upstream_network" {
        return "gemini_proxy_error";
    }
    if code == "upstream_overloaded" || status == 529 || status == 503 {
        return "gemini_upstream_unavailable";
    }
    if code == "model_not_found" || status == 404 {
        return "gemini_model_unavailable";
    }
    "gemini_inference_failed"
}

fn ts(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `extractGeminiLoopbackError(status, payload)`.
pub fn extract_loopback_error(status: i64, payload: Option<&Value>) -> Value {
    let err = payload
        .and_then(|p| p.get("error"))
        .filter(|e| e.is_object());
    let details = err.and_then(|e| e.get("details")).and_then(Value::as_array);
    let info = details.and_then(|d| {
        d.iter().find(|x| {
            x.is_object()
                && x.get("reason")
                    .and_then(Value::as_str)
                    .is_some_and(|r| !trim(r).is_empty())
        })
    });
    let meta = info
        .and_then(|i| i.get("metadata"))
        .filter(|m| m.is_object());
    let raw = ts(info.and_then(|i| i.get("reason")))
        .or_else(|| ts(err.and_then(|e| e.get("code"))))
        .unwrap_or_default();
    let mut out = Map::new();
    out.insert("code".into(), Value::from(map_public_error(&raw, status)));
    out.insert("http_status".into(), Value::from(status));
    if let Some(m) = ts(err.and_then(|e| e.get("message"))) {
        out.insert("message".into(), Value::from(m));
    }
    for k in ["upstream_reason", "validation_url", "appeal_url"] {
        if let Some(v) = ts(meta.and_then(|m| m.get(k))) {
            out.insert(k.into(), Value::from(v));
        }
    }
    Value::Object(out)
}

/// One run (`panelTestRuns` entry).
#[derive(Clone, Debug)]
pub struct Run {
    pub id: String,
    pub model: String,
    pub state: String,
    pub text: String,
    pub usage: Option<Value>,
    pub error: Option<Value>,
    pub sse_error: Option<Value>,
    pub evidence: Option<Value>,
    pub published: bool,
    automatic: bool,
    pub saw_finish: bool,
    pub cancelled: bool,
    pub timed_out: bool,
    pub deadline: i64,
}

impl Run {
    fn new(id: String, model: String, deadline: i64) -> Self {
        Self {
            id,
            model,
            state: "running".into(),
            text: String::new(),
            usage: None,
            error: None,
            sse_error: None,
            evidence: None,
            published: false,
            automatic: false,
            saw_finish: false,
            cancelled: false,
            timed_out: false,
            deadline,
        }
    }

    /// The object `runView` projects.
    pub fn result(&self) -> Value {
        let mut m = Map::new();
        if !self.published && self.state != "running" {
            return serde_json::json!({"state":"running","text":""});
        }
        m.insert("state".into(), Value::from(self.state.as_str()));
        m.insert("text".into(), Value::from(self.text.as_str()));
        if let Some(u) = &self.usage {
            m.insert("usage".into(), u.clone());
        }
        if let Some(e) = &self.error {
            m.insert("error".into(), e.clone());
        }
        Value::Object(m)
    }
}

fn nonneg_trunc(v: Option<&Value>) -> i64 {
    let n = crate::jsv::to_number(v);
    if n.is_finite() {
        n.trunc().max(0.0) as i64
    } else {
        0
    }
}

/// `parseGeminiSseChunkIntoRun(rawJson, run)`.
pub fn parse_sse_chunk(raw: &str, run: &mut Run) {
    let Ok(payload) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    if !payload.is_object() {
        return;
    }
    if let Some(e) = payload.get("error").filter(|e| e.is_object()) {
        let status = crate::jsv::to_number(e.get("code"));
        let status = if status.is_finite() && status != 0.0 {
            status as i64
        } else {
            502
        };
        run.sse_error = Some(extract_loopback_error(status, Some(&payload)));
        return;
    }
    let response = payload
        .get("response")
        .filter(|r| r.is_object())
        .unwrap_or(&payload);
    if let Some(e) = response.get("error").filter(|e| e.is_object()) {
        let status = crate::jsv::to_number(e.get("code"));
        let status = if status.is_finite() && status != 0.0 {
            status as i64
        } else {
            502
        };
        run.sse_error = Some(extract_loopback_error(status, Some(response)));
        return;
    }
    for cand in response
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        if !cand.is_object() {
            continue;
        }
        for part in cand
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(t) = part
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            else {
                continue;
            };
            if part.get("thought") == Some(&Value::Bool(true)) {
                continue;
            }
            if run.text.len() + t.len() <= PANEL_TEST_RUN_MAX_TEXT_BYTES {
                run.text.push_str(t);
            }
        }
        if let Some(f) = cand.get("finishReason").filter(|v| truthy(v))
            && f.as_str() != Some("FINISH_REASON_UNSPECIFIED")
        {
            run.saw_finish = true;
        }
    }
    if let Some(meta) = response.get("usageMetadata").filter(|m| m.is_object()) {
        let prompt = nonneg_trunc(meta.get("promptTokenCount"));
        let cached = prompt.min(nonneg_trunc(meta.get("cachedContentTokenCount")));
        let cand = nonneg_trunc(meta.get("candidatesTokenCount"));
        let thought = nonneg_trunc(meta.get("thoughtsTokenCount"));
        let raw_write = [
            "cachedWriteTokens",
            "cached_write_tokens",
            "cacheCreationInputTokenCount",
            "cache_creation_input_tokens",
        ]
        .iter()
        .map(|k| meta.get(*k))
        .find(|v| !crate::jsv::nullish(*v))
        .flatten();
        let write = raw_write.and_then(|v| {
            let n = crate::jsv::to_number(Some(v));
            n.is_finite().then(|| n.trunc().max(0.0) as i64)
        });
        let total = nonneg_trunc(meta.get("totalTokenCount"));
        let mut u = Map::new();
        u.insert("input_tokens".into(), Value::from((prompt - cached).max(0)));
        u.insert("output_tokens".into(), Value::from(cand + thought));
        if cached > 0 {
            u.insert("cache_read_tokens".into(), Value::from(cached));
        }
        if let Some(w) = write {
            u.insert("cache_creation_input_tokens".into(), Value::from(w));
            u.insert("cache_creation_tokens".into(), Value::from(w));
        }
        let total = if total != 0 {
            total
        } else {
            prompt + write.unwrap_or(0) + cand + thought
        };
        u.insert("total_tokens".into(), Value::from(total));
        run.usage = Some(Value::Object(u));
    }
}

/// SSE line splitter (`consumeStreamText` / `finalizeStream`).
#[derive(Default)]
pub struct SseState {
    buf: String,
    data: Vec<String>,
}

impl SseState {
    pub fn push(&mut self, chunk: &str, run: &mut Run) {
        self.buf.push_str(chunk);
        while let Some(idx) = self.buf.find('\n') {
            let mut line: String = self.buf[..idx].to_owned();
            self.buf.drain(..=idx);
            if line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() {
                self.flush(run);
                continue;
            }
            if let Some(v) = line.strip_prefix("data:") {
                self.data.push(v.strip_prefix(' ').unwrap_or(v).to_owned());
            }
        }
    }

    fn flush(&mut self, run: &mut Run) {
        if self.data.is_empty() {
            return;
        }
        let raw = self.data.join("\n");
        self.data.clear();
        let raw = trim(&raw);
        if !raw.is_empty() && raw != "[DONE]" {
            parse_sse_chunk(raw, run);
        }
    }

    /// `finalizeStream(state)`.
    pub fn finish(&mut self, run: &mut Run) {
        if !self.buf.is_empty() {
            self.push("\n", run);
        }
        self.flush(run);
        if run.cancelled {
            return;
        }
        if let Some(e) = run.sse_error.clone() {
            run.state = "failed".into();
            run.error = Some(e);
            return;
        }
        if trim(&run.text).is_empty() && !run.saw_finish {
            run.state = "failed".into();
            run.error = Some(crate::answer::obj([(
                "code",
                Value::from("gemini_inference_invalid_output"),
            )]));
            return;
        }
        run.state = "completed".into();
    }
}

/// The loopback response: status, content type, body chunks (as they arrive).
pub struct LoopbackResponse {
    pub evidence: Option<Value>,
    pub status: i64,
    pub content_type: String,
    pub chunks: tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
}

/// POST to the gateway's own public Gemini entry.
#[async_trait]
pub trait LoopbackPost: Send + Sync {
    async fn post(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        body: String,
    ) -> Result<LoopbackResponse, String>;
}

/// The loopback target (`resolveTestChatLoopback()`): base URL + master key.
#[derive(Clone, Debug)]
pub struct LoopbackTarget {
    pub base_url: String,
    pub api_key: String,
}

/// Test-chat model resolution and payload (G2 functions).
pub trait TestChatModels: Send + Sync {
    /// `resolveUpstreamModel(...)` + `isGeminiModelEnabled(...)` -> `(publicId, resolvedEffort)`,
    /// `None` = `gemini_model_unavailable`. `env_view` is the environment's projected view
    /// (for `model_efforts`), `raw_env` the host value.
    fn resolve(
        &self,
        model: &str,
        requested_effort: Option<&str>,
        thinking_disabled: bool,
        raw_env: &Value,
        env_view: &Value,
    ) -> Option<(String, Option<String>)>;
    /// `normalizeReasoningEffort(raw)`.
    fn normalize_effort(&self, raw: &str) -> Option<String>;
    /// `buildGeminiLoopbackPayload({ model, prompt, effort, thinkingDisabled })`.
    fn payload(
        &self,
        model: &str,
        prompt: &str,
        effort: Option<&str>,
        thinking_disabled: bool,
    ) -> Value;
}

/// The current Gemini model policy (`getGeminiModelPolicy()`).
pub type PolicySource =
    Arc<dyn Fn() -> Arc<vm2_catalog::gemini_policy::policy::ModelPolicy> + Send + Sync>;

/// The production [`TestChatModels`]: vm2-gemini's port of routes.mjs:6318-6362 and
/// `buildGeminiLoopbackPayload` (`vm2_gemini::loopback`) over the live model policy.
///
/// `resolve` derives `model_efforts` from the raw host value (`environmentView` runs the same
/// `collapseEnvModelList` over it) instead of reading the projected view, so the answer does not
/// depend on the environment catalog the panel's view was built with.
pub struct PolicyTestChatModels {
    pub policy: PolicySource,
}

impl TestChatModels for PolicyTestChatModels {
    fn resolve(
        &self,
        model: &str,
        requested_effort: Option<&str>,
        thinking_disabled: bool,
        raw_env: &Value,
        _env_view: &Value,
    ) -> Option<(String, Option<String>)> {
        let policy = (self.policy)();
        vm2_catalog::gemini_policy::loopback::resolve_test_chat_model(
            &policy,
            model,
            requested_effort,
            thinking_disabled,
            raw_env,
        )
        .map(|(id, effort)| (id, Some(effort)))
    }

    fn normalize_effort(&self, raw: &str) -> Option<String> {
        vm2_catalog::gemini_policy::catalog::normalize_reasoning_effort(Some(&Value::from(raw)))
    }

    fn payload(
        &self,
        model: &str,
        prompt: &str,
        effort: Option<&str>,
        thinking_disabled: bool,
    ) -> Value {
        let policy = (self.policy)();
        vm2_catalog::gemini_policy::loopback::loopback_payload(
            &policy,
            model,
            prompt,
            effort,
            thinking_disabled,
        )
    }
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// A run in flight or finished, and the task executing it.
type RunHandle = (
    Arc<Mutex<Run>>,
    tokio::task::AbortHandle,
    tokio::sync::watch::Receiver<bool>,
);

pub struct ModelTest {
    pub credential_generation: Option<String>,
    pub post: Arc<dyn LoopbackPost>,
    pub host: Arc<dyn crate::host_api::HostApi>,
    pub scheduler: Arc<dyn crate::collab::SchedulerView>,
    pub refresh: Option<Value>,
    pub automatic: bool,
}

/// `panelTestRuns` + the run executor.
pub struct TestRuns {
    runs: Mutex<HashMap<String, RunHandle>>,
    leader: AtomicBool,
    clock: Clock,
}

impl TestRuns {
    pub fn new(clock: Clock) -> Self {
        Self {
            runs: Mutex::new(HashMap::new()),
            leader: AtomicBool::new(true),
            clock,
        }
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    pub(crate) fn is_leader(&self) -> bool {
        self.leader.load(Ordering::Acquire)
    }

    pub(crate) fn set_leader(&self, leader: bool) -> Vec<(String, String)> {
        // Serialize with start. Each run lock also covers publishing the verdict,
        // so the old leader cannot write a result after the handover barrier.
        let mut runs = self.runs.lock();
        self.leader.store(leader, Ordering::Release);
        let mut pending = Vec::new();
        if !leader {
            for (id, (run, task, _)) in runs.drain() {
                let mut run = run.lock();
                if !run.published && !run.cancelled {
                    run.cancelled = true;
                    task.abort();
                    pending.push((id, run.model.clone()));
                }
            }
        }
        pending
    }

    /// `pruneExpiredPanelTestRuns()`.
    pub fn prune(&self) {
        let now = self.now();
        self.runs.lock().retain(|_, (r, h, _)| {
            if r.lock().deadline <= now {
                h.abort();
                false
            } else {
                true
            }
        });
    }

    /// `startPanelLoopbackTestRun(...)` -> run id.
    pub fn start(
        self: &Arc<Self>,
        env_id: &str,
        model: &str,
        payload: Value,
        target: &LoopbackTarget,
        run_id: String,
        test: ModelTest,
    ) -> Result<String, crate::error::PanelError> {
        self.prune();
        let mut runs = self.runs.lock();
        if !self.is_leader() {
            return Err(crate::error::PanelError::host(
                "gemini_host_unavailable",
                503,
            ));
        }
        if let Some((prev, _, _)) = runs.get(env_id) {
            let prev = prev.lock();
            if !prev.published {
                if prev.automatic && test.automatic && prev.model == model {
                    return Ok(prev.id.clone());
                }
                return Err(crate::error::PanelError::host("gemini_operation_busy", 409));
            }
        }
        let (done, completion) = tokio::sync::watch::channel(false);
        let run = Arc::new(Mutex::new(Run::new(
            run_id.clone(),
            model.to_owned(),
            self.now() + PANEL_TEST_RUN_TTL_MS,
        )));
        run.lock().automatic = test.automatic;
        let url = format!(
            "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
            target.base_url,
            url::form_urlencoded::byte_serialize(model.as_bytes())
                .collect::<String>()
                .replace('+', "%20")
        );
        let headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("accept".to_owned(), "text/event-stream".to_owned()),
            (
                "authorization".to_owned(),
                format!("Bearer {}", target.api_key),
            ),
            ("x-api-key".to_owned(), target.api_key.clone()),
            ("x-kin-pin-vm".to_owned(), env_id.to_owned()),
            ("x-kin-vm".to_owned(), format!("gemini:{env_id}")),
            ("user-agent".to_owned(), "kin-console-test/1.0".to_owned()),
        ];
        let body = vm2_catalog::gemini_policy::js::stringify(&payload);
        let r = run.clone();
        let me = self.clone();
        let id = env_id.to_owned();
        let model = model.to_owned();
        let task = tokio::spawn(async move {
            let post = test.post;
            let exec = async {
                execute(
                    r.clone(),
                    post.clone(),
                    url.clone(),
                    headers.clone(),
                    body.clone(),
                )
                .await;
                let (unauthorized, worker_only) = {
                    let state = r.lock();
                    let evidence = state.evidence.as_ref().or(state.sse_error.as_ref());
                    let unauthorized = evidence.is_some_and(|e| {
                        e["http_status"] == 401
                            && ![&e["upstream_reason"], &e["error_code"]]
                                .iter()
                                .filter_map(|code| code.as_str())
                                .any(|code| {
                                    code.eq_ignore_ascii_case("invalid_grant")
                                        || matches!(
                                            code,
                                            "oauth_revoked"
                                                | "oauth_reauth_required"
                                                | "gemini_oauth_required"
                                        )
                                })
                    });
                    (
                        unauthorized,
                        evidence.is_some_and(|e| e["upstream_status_source"] == "worker_http"),
                    )
                };
                if !unauthorized {
                    return;
                }
                let Some(refresh) = test.refresh else {
                    return;
                };
                match test.host.call("token-refresh", refresh).await {
                    Ok(res) if res["refreshed"] == true => {
                        {
                            let mut state = r.lock();
                            state.state = "running".into();
                            state.evidence = None;
                            state.error = None;
                            state.sse_error = None;
                            state.text.clear();
                            state.saw_finish = false;
                            state.usage = None;
                        }
                        execute(r.clone(), post, url, headers, body).await;
                    }
                    Ok(res)
                        if matches!(
                            res["error_code"].as_str(),
                            Some(
                                "invalid_grant"
                                    | "oauth_revoked"
                                    | "oauth_reauth_required"
                                    | "gemini_oauth_required"
                                    | "host_reauth_required"
                            )
                        ) =>
                    {
                        r.lock().evidence = Some(
                            serde_json::json!({"http_status":401,"error_code":res["error_code"]}),
                        );
                    }
                    // Listing models can succeed without exchanging a token. Keep the
                    // original 401 eligible for another model test in that case.
                    Ok(res) if !worker_only && res["ok"] == true => {}
                    _ => {
                        r.lock().evidence = Some(
                            serde_json::json!({"error_code":"transport_error","message":"oauth_refresh_failed"}),
                        );
                    }
                }
            };
            if tokio::time::timeout(
                std::time::Duration::from_millis(PANEL_TEST_RUN_TIMEOUT_MS),
                exec,
            )
            .await
            .is_err()
            {
                let mut g = r.lock();
                g.timed_out = true;
                g.evidence = None;
                g.sse_error = None;
                if !g.cancelled {
                    g.state = "failed".into();
                    g.error = Some(crate::answer::obj([(
                        "code",
                        Value::from("gemini_inference_timeout"),
                    )]));
                }
            }
            let mut result = r.lock();
            if !result.cancelled && me.is_leader() {
                let mut facts = result.evidence.clone().or_else(|| result.sse_error.clone()).unwrap_or_else(|| {
                    if result.state == "completed" {
                        serde_json::json!({"http_status":200})
                    } else {
                        serde_json::json!({"error_code":"transport_error", "message":result.error.as_ref().and_then(|e|e.get("code"))})
                    }
                });
                if let Some(generation) = test.credential_generation {
                    facts["credential_generation"] = Value::String(generation);
                }
                test.scheduler.model_result(&id, &model, &facts);
                result.evidence = Some(facts);
                result.published = true;
            }
            result.deadline = me.now() + PANEL_TEST_RUN_TTL_MS;
            done.send_replace(true);
        });
        runs.insert(env_id.to_owned(), (run, task.abort_handle(), completion));
        Ok(run_id)
    }

    /// The run of an environment when its id matches.
    pub fn get(&self, env_id: &str, run_id: &str) -> Option<Run> {
        self.prune();
        self.runs
            .lock()
            .get(env_id)
            .map(|(r, _, _)| r.lock().clone())
            .filter(|r| r.id == run_id)
    }

    pub fn invalidate(&self, env_id: &str) {
        if let Some((run, task, _)) = self.runs.lock().remove(env_id) {
            run.lock().cancelled = true;
            task.abort();
        }
    }

    pub async fn wait(&self, id: &str, run_id: &str) -> Result<Run, crate::error::PanelError> {
        let conflict = || crate::error::PanelError::host("gemini_environment_conflict", 409);
        let (run, _, mut completion) = self.runs.lock().get(id).cloned().ok_or_else(conflict)?;
        if run.lock().id != run_id {
            return Err(conflict());
        }
        completion
            .wait_for(|published| *published)
            .await
            .map_err(|_| conflict())?;
        Ok(run.lock().clone())
    }

    /// Cancel and forget a matching run; false = no such run.
    pub fn cancel(&self, env_id: &str, run_id: &str) -> bool {
        self.prune();
        let mut runs = self.runs.lock();
        let matches = runs
            .get(env_id)
            .is_some_and(|(r, _, _)| r.lock().id == run_id);
        if !matches {
            return false;
        }
        if let Some((r, h, _)) = runs.remove(env_id) {
            r.lock().cancelled = true;
            h.abort();
        }
        true
    }
}

/// `executeGeminiLoopbackRun` over [`LoopbackPost`].
async fn execute(
    run: Arc<Mutex<Run>>,
    post: Arc<dyn LoopbackPost>,
    url: String,
    headers: Vec<(String, String)>,
    body: String,
) {
    let fail = |run: &Arc<Mutex<Run>>, err: Value| {
        let mut g = run.lock();
        if !g.cancelled {
            g.state = "failed".into();
            g.error = Some(err);
        }
    };
    let res = match post.post(&url, headers, body).await {
        Ok(r) => r,
        Err(message) => {
            let mut e = Map::new();
            e.insert("code".into(), Value::from("gemini_inference_failed"));
            if !message.is_empty() {
                e.insert(
                    "message".into(),
                    Value::from(crate::jsv::slice16(&message, 300)),
                );
            }
            fail(&run, Value::Object(e));
            return;
        }
    };
    let status = if res.status == 0 { 502 } else { res.status };
    run.lock().evidence = res.evidence;
    let mut chunks = res.chunks;
    let mut collected = Vec::new();
    let sse = res
        .content_type
        .to_lowercase()
        .contains("text/event-stream");
    if status != 200 || !sse {
        while let Some(c) = chunks.recv().await {
            match c {
                Ok(b) => collected.extend_from_slice(&b),
                Err(m) => {
                    let mut e = Map::new();
                    e.insert("code".into(), Value::from("gemini_inference_failed"));
                    e.insert("message".into(), Value::from(crate::jsv::slice16(&m, 300)));
                    fail(&run, Value::Object(e));
                    return;
                }
            }
        }
        let text = String::from_utf8_lossy(&collected).into_owned();
        if status != 200 {
            let payload = if text.is_empty() {
                None
            } else {
                Some(serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
                    crate::answer::obj([(
                        "error",
                        crate::answer::obj([(
                            "message",
                            Value::from(crate::jsv::slice16(&text, 600)),
                        )]),
                    )])
                }))
            };
            fail(&run, extract_loopback_error(status, payload.as_ref()));
            return;
        }
        let mut g = run.lock();
        if !text.is_empty() {
            parse_sse_chunk(&text, &mut g);
        }
        SseState::default().finish(&mut g);
        return;
    }
    let mut state = SseState::default();
    let mut pending: Vec<u8> = Vec::new();
    while let Some(c) = chunks.recv().await {
        match c {
            Ok(b) => {
                pending.extend_from_slice(&b);
                // TextDecoder stream mode: keep an incomplete UTF-8 tail for the next chunk.
                let valid = match std::str::from_utf8(&pending) {
                    Ok(_) => pending.len(),
                    Err(e) if e.error_len().is_none() => e.valid_up_to(),
                    Err(_) => pending.len(),
                };
                let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
                pending.drain(..valid);
                state.push(&text, &mut run.lock());
            }
            Err(m) => {
                let mut e = Map::new();
                e.insert("code".into(), Value::from("gemini_inference_failed"));
                e.insert("message".into(), Value::from(crate::jsv::slice16(&m, 300)));
                fail(&run, Value::Object(e));
                return;
            }
        }
    }
    if !pending.is_empty() {
        let tail = String::from_utf8_lossy(&pending).into_owned();
        state.push(&tail, &mut run.lock());
    }
    state.finish(&mut run.lock());
}

/// `validPrompt(value)`.
pub fn valid_prompt(v: Option<&Value>) -> bool {
    let Some(s) = v.and_then(Value::as_str) else {
        return false;
    };
    crate::jsv::len16(s) <= 4096 && s.len() <= 4096 && !trim(s).is_empty()
}

/// The effort fields of a test-chat body -> (raw lowercased, thinking disabled).
pub fn effort_of(body: &Value) -> (String, bool) {
    let pick = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
    };
    let raw = pick("effort")
        .or_else(|| pick("reasoning_effort"))
        .unwrap_or_default();
    let disabled = matches!(raw.as_str(), "none" | "off" | "disabled" | "0");
    (raw, disabled)
}
