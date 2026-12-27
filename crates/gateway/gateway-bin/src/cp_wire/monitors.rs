//! Account warm-up monitor, VM test schedule runner, health probe monitor (`vm2-monitors`),
//! and panel test-chat / count-tokens in-process loopback over `kin-gateway`'s own Axum router.
//!
//! Ported from `vm2d/src/wire/monitors.rs` onto `kin-gateway`'s shared runtime:
//! - [`InProcessChat`]: sends `POST /v1/messages` and `POST /v1/messages/count_tokens` directly
//!   into `kin-gateway`'s internal dataplane Axum router (`oneshot`) — no loopback socket and no
//!   second gateway process;
//! - [`Shared`]: reuses `AccountQuotaBook` (`cp_wire::p6r`), `PolicyStore` (`vm2-catalog` /
//!   `vm2_sched_helpers::dataplane::model_policy::ModelPolicy`), `SchedulerEngine`, `SlotPlane`,
//!   and `vm2_store::Store` (zero `vm2-dataplane` dependency);
//! - [`WarmupWorldImpl`], [`ScheduleRows`], [`ScheduleWorldImpl`], [`HealthWorldImpl`],
//!   [`PanelMonitors`], and [`LateMonitors`] back `warmup-monitor`, `vm-test-schedule`,
//!   `health-probe`, `health-probe:google`, `POST /api/panel/vms/:id/test-chat`,
//!   `POST /api/panel/vms/:id/count-tokens`, and `/api/panel/health-probe`.

use crate::cp_routes::codex_cred_runtime::GptPolicyCache;
use crate::cp_wire::p6r::AccountQuotaBook;
use crate::cp_wire::slots::{ResyncCallback, SlotPlane};
use axum::Router;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt as _;
use vm2_catalog::PolicyStore;
use vm2_monitors::test_chat::{ChatReply, ChatRequest, ChatTransport, TransportError};
use vm2_sched_helpers::dataplane::model_policy::ModelPolicy;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slotjobs::world::BoxFut;

/// `runVmTestChat` / `count_tokens` request → `kin-gateway`'s own internal dataplane Axum router
/// (in-process `oneshot`, no socket and no second gateway).
pub struct InProcessChat {
    pub router: Router,
}

/// The Rust dataplane honors master-key + `x-kin-vm` / `x-kin-pin-vm` pinning
/// (`is_panel_diagnostics_request`) and `x-kin-health-real: 1`.
pub const DATAPLANE_PIN_READY: bool = true;

impl ChatTransport for InProcessChat {
    fn send<'a>(&'a self, req: &'a ChatRequest) -> BoxFut<'a, Result<ChatReply, TransportError>> {
        Box::pin(async move {
            if !DATAPLANE_PIN_READY {
                return Err(TransportError {
                    aborted: false,
                    code: "pin_unsupported".into(),
                    message: "data plane does not honor the x-kin-vm pin yet; request not sent"
                        .into(),
                });
            }
            let mut headers = http::HeaderMap::new();
            let mut stream_idle_ms: Option<u64> = None;
            let mut max_body_bytes: Option<usize> = None;
            for (k, v) in &req.headers {
                if k.eq_ignore_ascii_case("x-kin-stream-idle-ms") {
                    stream_idle_ms = v.trim().parse::<u64>().ok().filter(|n| *n > 0);
                    continue;
                }
                if k.eq_ignore_ascii_case("x-kin-max-body-bytes") {
                    max_body_bytes = v.trim().parse::<usize>().ok().filter(|n| *n > 0);
                    continue;
                }
                if let (Ok(n), Ok(v)) = (
                    http::HeaderName::from_bytes(k.as_bytes()),
                    http::HeaderValue::from_str(v),
                ) {
                    headers.append(n, v);
                }
            }
            let body = serde_json::to_vec(&req.body).unwrap_or_default();
            if let Ok(v) = http::HeaderValue::from_str(&body.len().to_string()) {
                headers.insert(http::header::CONTENT_LENGTH, v);
            }
            let mut builder = axum::http::Request::builder().method("POST").uri(req.path);
            if let Some(h) = builder.headers_mut() {
                *h = headers;
            }
            let Ok(mut request) = builder.body(axum::body::Body::from(body)) else {
                return Err(TransportError {
                    aborted: false,
                    code: "ERR_INVALID_ARG".into(),
                    message: "invalid request".into(),
                });
            };
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            ));
            let router = self.router.clone();
            // Spawn onto a fresh Tokio task so the inner dataplane Router::oneshot call does not
            // nest its stack frame on top of the outer control-plane HTTP handler stack.
            enum BodyOutcome {
                Data(Vec<u8>),
                IdleTimeout,
                Overflow,
                Err(String),
            }
            let mut handle = tokio::spawn(async move {
                let resp = match router.oneshot(request).await {
                    Ok(resp) => resp,
                    Err(infallible) => match infallible {},
                };
                let status = resp.status().as_u16();
                let mut h = Map::new();
                for (k, v) in resp.headers() {
                    h.insert(
                        k.as_str().to_ascii_lowercase(),
                        json!(v.to_str().unwrap_or("")),
                    );
                }
                let ct = h
                    .get("content-type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let body_out = if stream_idle_ms.is_none() && max_body_bytes.is_none() {
                    match axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024).await {
                        Ok(b) => BodyOutcome::Data(b.to_vec()),
                        Err(e) => BodyOutcome::Err(e.to_string()),
                    }
                } else {
                    use http_body_util::BodyExt;
                    let cap = max_body_bytes.unwrap_or(64 * 1024 * 1024);
                    let mut body_stream = resp.into_body();
                    let mut buf = Vec::new();
                    loop {
                        let next = match stream_idle_ms {
                            Some(idle) => match tokio::time::timeout(
                                Duration::from_millis(idle),
                                body_stream.frame(),
                            )
                            .await
                            {
                                Ok(v) => v,
                                Err(_) => {
                                    drop(body_stream);
                                    break BodyOutcome::IdleTimeout;
                                }
                            },
                            None => body_stream.frame().await,
                        };
                        match next {
                            None => break BodyOutcome::Data(buf),
                            Some(Err(e)) => break BodyOutcome::Err(e.to_string()),
                            Some(Ok(frame)) => {
                                if let Ok(chunk) = frame.into_data() {
                                    if buf.len().saturating_add(chunk.len()) > cap {
                                        drop(body_stream);
                                        break BodyOutcome::Overflow;
                                    }
                                    buf.extend_from_slice(&chunk);
                                }
                            }
                        }
                    }
                };
                (status, h, ct, body_out)
            });
            match tokio::time::timeout(Duration::from_millis(req.timeout_ms), &mut handle).await {
                Err(_) => {
                    handle.abort();
                    Err(TransportError {
                        aborted: true,
                        code: "aborted".into(),
                        message: String::new(),
                    })
                }
                Ok(Err(e)) => Err(TransportError {
                    aborted: e.is_cancelled(),
                    code: "fetch_error".into(),
                    message: e.to_string(),
                }),
                Ok(Ok((_, _, _, BodyOutcome::IdleTimeout))) => Err(TransportError {
                    aborted: false,
                    code: "stream_idle_timeout".into(),
                    message: "stream idle timeout".into(),
                }),
                Ok(Ok((_, _, _, BodyOutcome::Overflow))) => Err(TransportError {
                    aborted: false,
                    code: "output_overflow".into(),
                    message: "response stream exceeded byte limit".into(),
                }),
                Ok(Ok((_, _, _, BodyOutcome::Err(e)))) => Err(TransportError {
                    aborted: false,
                    code: "fetch_error".into(),
                    message: e,
                }),
                Ok(Ok((status, headers, content_type, BodyOutcome::Data(body)))) => Ok(ChatReply {
                    status,
                    headers,
                    content_type,
                    body,
                }),
            }
        })
    }
}

/// What the three monitors (`WarmupMonitor`, `VmTestScheduleRunner`, `HealthProbeMonitor`) and
/// the panel's test-chat / count-tokens handlers share.
#[derive(Clone)]
pub struct Shared {
    pub plane: Arc<SlotPlane>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub chat: Arc<InProcessChat>,
    pub api_key: String,
    pub quota: Arc<AccountQuotaBook>,
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
    pub store: vm2_store::Store,
    pub policy: Arc<PolicyStore>,
    pub gpt_policy: Arc<GptPolicyCache>,
    pub data_dir: PathBuf,
    pub http_client: reqwest::Client,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl Shared {
    fn records(&self) -> Vec<Value> {
        self.plane
            .records()
            .into_iter()
            .map(|o| vm2_slot::json_bridge::to_serde(&JsValue::Object(o)))
            .collect()
    }

    fn record(&self, id: &str) -> Option<Value> {
        self.plane
            .vm_store
            .read(id)
            .ok()
            .flatten()
            .map(|o| vm2_slot::json_bridge::to_serde(&JsValue::Object(o)))
    }

    /// The account row of a slot in the shared `AccountQuotaBook` (`accountQuota` L1).
    fn account_of(&self, vm: &Value) -> Option<Value> {
        let key = vm2_schedcfg::claude::resolve_account_session_key(vm);
        if vm2_sched_helpers::claude::scoped_identity(&key).is_some() {
            return vm2_sched_helpers::claude::lookup(&key, vm["id"].as_str()?, |k| {
                self.quota.account(k).map(Value::Object)
            });
        }
        let keys = [
            vm.pointer("/claude/account_uuid"),
            vm.get("account_uuid"),
            vm.get("id"),
        ];
        keys.iter()
            .flatten()
            .filter_map(|k| k.as_str())
            .find_map(|k| self.quota.account(k))
            .map(Value::Object)
    }

    /// Panel `POST /api/panel/vms/:id/test-chat`: executes `runVmTestChat` over the in-process
    /// gateway dataplane router with `node_cooldown` rewrite and 401 revoked-token probe recording.
    pub async fn panel_test_chat(&self, vm_id: &str, args: &Value) -> Value {
        if args["fingerprint"].is_object() {
            return self.fingerprint_sample(vm_id, args).await;
        }
        let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
        let mut out = self
            .test_chat(
                vm_id,
                TestArgs {
                    model: s("model"),
                    prompt: s("prompt"),
                    max_tokens: args.get("max_tokens"),
                    reasoning_effort: args.get("reasoning_effort").and_then(Value::as_str),
                    timeout_ms: args.get("timeout_ms"),
                    extra: &[],
                    require_codex_terminal: args
                        .get("require_codex_terminal")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    extra_input_content: None,
                    skip_model_policy_check: false,
                    max_text_chars: None,
                },
            )
            .await;
        self.panel_test_chat_after(vm_id, &mut out).await;
        out
    }

    /// Audio and follow-up probes reuse the in-process `run_vm_test_chat`
    /// `/v1/responses` slot test interface with an isolated throwaway `x-session-id`.
    pub async fn probe_codex_degradation(
        &self,
        vm_id: &str,
        model: &str,
        session_id: &str,
        timeout_ms: u64,
        prompt: &str,
        audio: Option<&Value>,
    ) -> Value {
        let timeout_val = json!(timeout_ms);
        let extra_hdrs = [("x-session-id", session_id), ("session-id", session_id)];
        self.test_chat(
            vm_id,
            TestArgs {
                model,
                prompt,
                max_tokens: None,
                reasoning_effort: Some(vm2_monitors::openai_degraded::PROBE_REASONING_EFFORT),
                timeout_ms: Some(&timeout_val),
                extra: &extra_hdrs,
                require_codex_terminal: true,
                extra_input_content: audio.map(std::slice::from_ref),
                skip_model_policy_check: true,
                max_text_chars: None,
            },
        )
        .await
    }

    pub async fn probe_codex_pelican(
        &self,
        vm_id: &str,
        model: &str,
        prompt: &str,
        reasoning_effort: &str,
        session_id: &str,
        timeout_ms: u64,
    ) -> Value {
        let timeout_val = json!(timeout_ms);
        let extra_hdrs = [
            ("x-session-id", session_id),
            ("session-id", session_id),
            // SSE framing costs a few hundred bytes per token; `max_text_chars` bounds the text.
            ("x-kin-max-body-bytes", "33554432"),
        ];
        self.test_chat(
            vm_id,
            TestArgs {
                model,
                prompt,
                max_tokens: None,
                reasoning_effort: Some(reasoning_effort),
                timeout_ms: Some(&timeout_val),
                extra: &extra_hdrs,
                require_codex_terminal: true,
                extra_input_content: None,
                skip_model_policy_check: true,
                max_text_chars: Some(262_144),
            },
        )
        .await
    }

    /// One Dubias sample (`dubias-v1`), for the panel and the scheduled plugin. The binding ties
    /// the samples of a round to one credential of the slot.
    pub async fn fingerprint_sample(&self, id: &str, args: &Value) -> Value {
        let failure = |code: &str| json!({"ok": false, "vm_id": id, "error": {"code": code}});
        let field = |k: &str| args.get(k).and_then(Value::as_str);
        let fingerprint = &args["fingerprint"];
        let round = fingerprint["round"]
            .as_str()
            .filter(|r| !r.is_empty() && r.len() <= 64);
        let (Some(model), Some(prompt), Some(round)) = (field("model"), field("prompt"), round)
        else {
            return failure("fingerprint_invalid_request");
        };
        if fingerprint["method"] != "dubias-v1" {
            return failure("fingerprint_invalid_request");
        }
        let Some(binding) = self.fingerprint_binding(id) else {
            return failure("fingerprint_unavailable");
        };
        if !fingerprint["binding"].is_null() && fingerprint["binding"] != binding.as_str() {
            return failure("fingerprint_stale");
        }
        let session_id = format!("dubias-probe-{}", uuid::Uuid::new_v4().simple());
        let headers = [
            ("x-session-id", session_id.as_str()),
            ("session-id", session_id.as_str()),
            ("x-kin-stream-idle-ms", "75000"),
            ("x-kin-max-body-bytes", "524288"),
        ];
        let timeout = json!(360_000);
        let mut out = self
            .test_chat(
                id,
                TestArgs {
                    model,
                    prompt,
                    max_tokens: None,
                    reasoning_effort: Some(field("reasoning_effort").unwrap_or("low")),
                    timeout_ms: Some(&timeout),
                    extra: &headers,
                    require_codex_terminal: true,
                    extra_input_content: None,
                    skip_model_policy_check: false,
                    max_text_chars: Some(16_384),
                },
            )
            .await;
        self.panel_test_chat_after(id, &mut out).await;
        if out["ok"] == true && self.fingerprint_binding(id).as_ref() != Some(&binding) {
            return failure("fingerprint_stale");
        }
        if out["error"]["code"] != "node_cooldown"
            && out["error"]["message"]
                .as_str()
                .is_some_and(pinned_node_busy)
        {
            return failure("fingerprint_unavailable");
        }
        vm2_monitors::dubias_fingerprint::sample_reply(id, out, round, &binding)
    }

    /// Opaque digest of the slot's account identity and credential generation.
    fn fingerprint_binding(&self, id: &str) -> Option<String> {
        use sha2::Digest as _;
        let (identity, version) = super::plugins::probe_binding(&self.record(id)?)?;
        let digest = sha2::Sha256::digest(json!([id, identity, version]).to_string());
        Some(digest.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Post-request panel steps of `runVmTestChat`:
    /// 1. Refused pin while the slot sits in a scheduler cooldown (`opts.nodePenalty`) is reported
    ///    as `node_cooldown`;
    /// 2. 401 naming a revoked token records `last_probe` (`source: 'test-chat'`) in `AccountQuotaBook`.
    async fn panel_test_chat_after(&self, vm_id: &str, out: &mut Value) {
        let cred = out
            .get("credential_mode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let status = out.get("status").and_then(Value::as_u64).unwrap_or(0);
        let Some(message) = out.get("error").filter(|e| e.is_object()).map(|e| {
            e.get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        }) else {
            return;
        };
        let setup_or_key = status == 401
            && matches!(
                cred.as_str(),
                "setup-token" | "official-setup-token" | "apikey"
            );
        let penalty = if !setup_or_key && pinned_node_busy(&message) {
            self.node_penalty(vm_id).await
        } else {
            None
        };
        if let Some(p) = penalty {
            let Some(err) = out.get_mut("error") else {
                return;
            };
            let now = (self.now)();
            let (until, reason) = (p.until, p.reason);
            let left = ((until - now as f64) / 1000.0).ceil().max(1.0) as i64;
            err["type"] = json!("api_error");
            err["code"] = json!("node_cooldown");
            err["message"] = json!(format!(
                "该实例处于调度冷却（node_cooldown，原因 {reason}），剩余约 {} 分 {} 秒；不是并发泄漏或上游过载。可在实例详情清除限制后重试。",
                left / 60,
                left % 60
            ));
            err["upstream_message"] = json!(message);
            let rewritten = err["message"].clone();
            if let Some(log) = out.get_mut("log").and_then(Value::as_array_mut) {
                if let Some(line) = log.iter_mut().rev().find(|l| l["level"] == "error") {
                    let new = out_message(&line["message"], status, &message, &rewritten);
                    line["message"] = new;
                }
            }
        }
        let Some(err) = out.get("error").filter(|e| e.is_object()) else {
            return;
        };
        let msg = [err.get("message"), err.get("upstream_message")]
            .into_iter()
            .flatten()
            .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
            .unwrap_or("");
        if status == 401 && msg.to_ascii_lowercase().contains("revoked") {
            let account = self
                .record(vm_id)
                .map(|vm| vm2_schedcfg::claude::resolve_account_session_key(&vm))
                .unwrap_or_else(|| vm_id.to_owned());
            let error = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.quota.record_last_probe(
                &account,
                &json!({ "ok": false, "source": "test-chat", "error": error, "status": 401 }),
            );
        }
    }

    /// `poolScheduler.nodePenalties().get(vmId)`: active rows of `scheduler_node_penalties`
    /// overlaid with the live `SchedulerEngine` snapshot.
    async fn node_penalty(&self, vm_id: &str) -> Option<NodePenalty> {
        let now = (self.now)();
        let rows = self
            .store
            .scheduler_pools()
            .list_active_node_penalties(Some(now))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| PenaltyRow {
                node_type: r.node_type,
                node_id: r.node_id,
                model_scope: r.model_scope,
                reason: r.reason,
                cooldown_until_ms: r.cooldown_until_ms as f64,
                ladder_step: r.ladder_step as f64,
            })
            .collect::<Vec<_>>();
        let live: Vec<LivePenaltyNode> = self
            .engine
            .live_snapshot()
            .nodes
            .iter()
            .map(|n| LivePenaltyNode {
                node_type: n.node_type.as_str().to_owned(),
                node_id: n.node_id.to_string(),
                permanent_unschedulable: n.permanent_unschedulable,
                node_cooldown_until_ms: n.node_cooldown_until_ms as f64,
                node_cooldown_reason: n.node_cooldown_reason.as_ref().map(|r| r.to_string()),
                consecutive_failures: f64::from(n.consecutive_failures),
            })
            .collect();
        active_node_penalties(&rows, Some(&live), now as f64).remove(vm_id)
    }

    /// `runVmCountTokensLoopback({ vmId, body, timeoutMs })`: sends `POST /v1/messages/count_tokens`
    /// with the master key and `x-kin-pin-vm` / `x-kin-vm` through the in-process dataplane router.
    pub async fn count_tokens_loopback(&self, vm_id: &str, body: &Value, timeout_ms: f64) -> Value {
        let key = trim_js(&self.api_key);
        let id = trim_js(vm_id);
        if key.is_empty() || id.is_empty() {
            return json!({
                "ok": false,
                "status": 503,
                "body": { "error": { "code": "missing_api_key", "message": "gateway loopback unavailable" } },
                "via": "v1-loopback"
            });
        }
        let t = if timeout_ms.is_finite() && timeout_ms != 0.0 {
            timeout_ms
        } else {
            45_000.0
        };
        let req = ChatRequest {
            path: "/v1/messages/count_tokens",
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("authorization".into(), format!("Bearer {key}")),
                ("x-api-key".into(), key.to_owned()),
                ("x-kin-pin-vm".into(), id.to_owned()),
                ("x-kin-vm".into(), id.to_owned()),
                (
                    "user-agent".into(),
                    vm2_monitors::test_chat::TEST_USER_AGENT.into(),
                ),
                ("anthropic-version".into(), "2023-06-01".into()),
            ],
            body: if body.is_null() {
                json!({})
            } else {
                body.clone()
            },
            timeout_ms: t.clamp(5_000.0, 120_000.0) as u64,
        };
        match self.chat.send(&req).await {
            Err(e) => json!({
                "ok": false,
                "status": 502,
                "body": { "error": {
                    "code": if e.aborted { "aborted".to_owned() } else if e.code.is_empty() { "loopback_error".to_owned() } else { e.code.clone() },
                    "message": if e.aborted { "loopback /v1/messages/count_tokens timed out".to_owned() } else { vm2_core::jscompat_local::utf16_prefix(&e.message, 300).to_owned() },
                } },
                "via": "v1-loopback",
            }),
            Ok(reply) => {
                let status = if reply.status == 0 { 502 } else { reply.status };
                let parsed = match serde_json::from_slice::<Value>(&reply.body) {
                    Ok(v) => v,
                    Err(_) => {
                        let txt = String::from_utf8_lossy(&reply.body);
                        if txt.is_empty() {
                            Value::Null
                        } else {
                            json!({ "error": { "message": vm2_core::jscompat_local::utf16_prefix(&txt, 500) } })
                        }
                    }
                };
                json!({
                    "ok": (200..300).contains(&status),
                    "status": status,
                    "body": parsed,
                    "via": "v1-loopback"
                })
            }
        }
    }

    async fn test_chat(&self, vm_id: &str, args: TestArgs<'_>) -> Value {
        let routing = (self.routing)();
        let vm = self.record(vm_id);
        let is_codex = vm
            .as_ref()
            .is_some_and(|v| vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(v)));
        let policy_now = self.policy.claude.load();
        let policy = &*policy_now;
        let gpt_policy = is_codex.then(|| self.gpt_policy.policy());
        let default_model = if let Some(ref gp) = gpt_policy {
            vm2_monitors::test_chat::default_gpt_test_model(gp)
        } else {
            vm2_monitors::test_chat::default_test_model(policy)
        };
        let codex_has_credential = vm
            .as_ref()
            .filter(|_| is_codex)
            .map(|v| crate::cp_routes::vm_codex::has_codex_credential(&self.plane.project_root, v));
        let codex_catalog_ver = if is_codex {
            let configured = routing
                .pointer("/codex/catalog_client_version")
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(
                crate::cp_routes::codex_catalog::resolve_codex_catalog_version_for(
                    &self.http_client,
                    &self.data_dir,
                    configured,
                )
                .await,
            )
        } else {
            None
        };
        let now = self.now.clone();
        let clock = move || now();
        vm2_monitors::test_chat::run_vm_test_chat(
            vm2_monitors::test_chat::ChatInputs {
                vm: vm.as_ref(),
                vm_id,
                routing: &routing,
                policy,
                gpt_policy: gpt_policy.as_ref(),
                api_key: &self.api_key,
                model: args.model,
                prompt: args.prompt,
                max_tokens: args.max_tokens,
                reasoning_effort: args.reasoning_effort,
                timeout_ms: args.timeout_ms,
                extra_headers: args.extra,
                now: &clock,
                default_model: default_model.as_deref(),
                codex_has_credential,
                codex_catalog_version: codex_catalog_ver
                    .as_ref()
                    .map(|r| r.as_deref().map_err(|e| *e)),
                require_codex_terminal: args.require_codex_terminal,
                extra_input_content: args.extra_input_content,
                skip_model_policy_check: args.skip_model_policy_check,
                max_text_chars: args.max_text_chars,
            },
            self.chat.as_ref(),
        )
        .await
    }
}

/// One `scheduler_node_penalties` row as `activeNodePenalties` reads it.
pub struct PenaltyRow {
    pub node_type: String,
    pub node_id: String,
    pub model_scope: String,
    pub reason: String,
    pub cooldown_until_ms: f64,
    pub ladder_step: f64,
}

/// The live snapshot fields `activeNodePenalties`' overlay reads.
pub struct LivePenaltyNode {
    pub node_type: String,
    pub node_id: String,
    pub permanent_unschedulable: bool,
    pub node_cooldown_until_ms: f64,
    pub node_cooldown_reason: Option<String>,
    pub consecutive_failures: f64,
}

/// `{ until, reason, ladder_step, node_type }`.
#[derive(Clone, Debug, PartialEq)]
pub struct NodePenalty {
    pub until: f64,
    pub reason: String,
    pub ladder_step: f64,
    pub node_type: String,
}

const PERMANENT_PENALTY_THRESHOLD_MS: f64 = 8e15;

/// `activeNodePenalties(nowMs)` (default node types, PG branch): persisted cooldowns overlaid
/// with the live `SchedulerEngine` snapshot, keyed by VM id.
pub fn active_node_penalties(
    rows: &[PenaltyRow],
    live: Option<&[LivePenaltyNode]>,
    now: f64,
) -> HashMap<String, NodePenalty> {
    const ALLOWED: [&str; 3] = ["claude_vm", "codex_vm", "gemini_env"];
    let mut out: HashMap<String, NodePenalty> = HashMap::new();
    for row in rows {
        let scope = if row.model_scope.is_empty() {
            "*"
        } else {
            row.model_scope.as_str()
        };
        if !ALLOWED.contains(&row.node_type.as_str()) || scope != "*" {
            continue;
        }
        let until = if row.cooldown_until_ms.is_finite() {
            row.cooldown_until_ms
        } else {
            0.0
        };
        if until <= now || until >= PERMANENT_PENALTY_THRESHOLD_MS {
            continue;
        }
        if out.get(&row.node_id).is_some_and(|p| p.until >= until) {
            continue;
        }
        out.insert(
            row.node_id.clone(),
            NodePenalty {
                until,
                reason: if row.reason.is_empty() {
                    "cooldown".into()
                } else {
                    row.reason.clone()
                },
                ladder_step: if row.ladder_step.is_finite() {
                    row.ladder_step
                } else {
                    0.0
                },
                node_type: row.node_type.clone(),
            },
        );
    }
    for n in live.unwrap_or(&[]) {
        if !ALLOWED.contains(&n.node_type.as_str()) {
            continue;
        }
        let id = n.node_id.trim().to_owned();
        if id.is_empty() || n.permanent_unschedulable {
            continue;
        }
        let until = if n.node_cooldown_until_ms.is_finite() {
            n.node_cooldown_until_ms
        } else {
            0.0
        };
        if until <= now {
            out.remove(&id);
            continue;
        }
        if until >= PERMANENT_PENALTY_THRESHOLD_MS {
            continue;
        }
        if out.get(&id).is_some_and(|p| p.until >= until) {
            continue;
        }
        out.insert(
            id,
            NodePenalty {
                until,
                reason: n
                    .node_cooldown_reason
                    .clone()
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "cooldown".into()),
                ladder_step: n.consecutive_failures,
                node_type: n.node_type.clone(),
            },
        );
    }
    out
}

fn pinned_node_busy(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(i) = rest.find("pinned node ") {
        let after = &rest[i + "pinned node ".len()..];
        let word_len = after
            .find(|c: char| c.is_whitespace())
            .unwrap_or(after.len());
        if word_len > 0 && after[word_len..].starts_with(" is busy") {
            return true;
        }
        rest = &rest[i + 1..];
    }
    false
}

fn out_message(line: &Value, status: u64, old: &str, new: &Value) -> Value {
    let want = format!("失败 status={status}: {old}");
    if line.as_str() == Some(want.as_str()) {
        json!(format!(
            "失败 status={status}: {}",
            new.as_str().unwrap_or("")
        ))
    } else {
        line.clone()
    }
}

fn trim_js(s: &str) -> &str {
    vm2_core::jscompat_local::string::js_trim(s)
}

struct TestArgs<'a> {
    model: &'a str,
    prompt: &'a str,
    max_tokens: Option<&'a Value>,
    reasoning_effort: Option<&'a str>,
    timeout_ms: Option<&'a Value>,
    extra: &'a [(&'a str, &'a str)],
    require_codex_terminal: bool,
    extra_input_content: Option<&'a [Value]>,
    skip_model_policy_check: bool,
    max_text_chars: Option<usize>,
}

// ---- warm-up ---------------------------------------------------------------------------------

pub struct WarmupWorldImpl(pub Shared);

impl vm2_monitors::warmup::WarmupWorld for WarmupWorldImpl {
    fn list(&self) -> Vec<Value> {
        self.0.records()
    }

    fn pool_rows(&self) -> BoxFut<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let c = self.0.store.db().heavy().await.map_err(|e| e.to_string())?;
            let rows = c
                .query(
                    "SELECT id, COALESCE(enabled, 1) AS enabled, COALESCE(provider_scope, 'mixed') AS provider_scope FROM scheduler_pools",
                    &[],
                )
                .await
                .map_err(|e| e.to_string())?;
            Ok(rows
                .iter()
                .map(|r| {
                    json!({
                        "id": r.get::<_, String>(0),
                        "enabled": r.get::<_, i32>(1),
                        "provider_scope": r.get::<_, String>(2),
                    })
                })
                .collect())
        })
    }

    fn member_rows(&self) -> BoxFut<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let c = self.0.store.db().heavy().await.map_err(|e| e.to_string())?;
            let rows = c
                .query(
                    "SELECT pool_id, node_id FROM scheduler_pool_members WHERE node_type = 'claude_vm' AND COALESCE(enabled, 1) = 1",
                    &[],
                )
                .await
                .map_err(|e| e.to_string())?;
            Ok(rows
                .iter()
                .map(|r| json!({ "pool_id": r.get::<_, String>(0), "node_id": r.get::<_, String>(1) }))
                .collect())
        })
    }

    fn fatal_count<'a>(
        &'a self,
        vm_id: &'a str,
        since: &'a str,
    ) -> BoxFut<'a, Result<f64, String>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT count(*) AS c FROM usage_logs WHERE vm_id = $1 AND created_at >= $2 AND {}",
                vm2_monitors::warmup::FATAL_ERROR_SQL
            );
            count(&self.0.store, &sql, vm_id, since).await
        })
    }

    fn success_count<'a>(
        &'a self,
        vm_id: &'a str,
        cutoff: &'a str,
    ) -> BoxFut<'a, Result<f64, String>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT count(*) AS c FROM usage_logs WHERE vm_id = $1 AND created_at >= $2 AND {}",
                vm2_panel::handlers::usage_logs::success_pred()
            );
            count(&self.0.store, &sql, vm_id, cutoff).await
        })
    }

    fn locked<'a>(
        &'a self,
        vm_id: &'a str,
        job: BoxFut<'static, vm2_monitors::warmup::LockedOut>,
    ) -> BoxFut<'a, vm2_monitors::warmup::LockedOut> {
        Box::pin(async move {
            self.0
                .plane
                .lifecycle
                .exec
                .run(vm_id, || job)
                .await
                .map_err(|e| e.to_string())?
        })
    }

    fn load<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Option<Value>> {
        Box::pin(async move { self.0.record(vm_id) })
    }

    fn save<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let id = vm
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let Some(obj) = vm2_slot::json_bridge::object_from_serde(vm) else {
                return Err("record is not an object".into());
            };
            let obj = self
                .0
                .plane
                .vm_store
                .write_kept(&id, &obj)
                .map_err(|e| e.to_string())?;
            let _ =
                vm2_slot::lifecycle::VmPgMirror::upsert(self.0.plane.mirror.as_ref(), &obj).await;
            Ok(())
        })
    }

    fn inherit_rpm<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let routing = (self.0.routing)();
            let Some(vm) = self.0.record(vm_id) else {
                return;
            };
            let (_, tier_rpm) =
                vm2_panel::handlers::slots::patch::inherit_tier_limits(&routing, &vm);
            let v = if tier_rpm.is_finite() {
                tier_rpm.clamp(0.0, 1e6)
            } else {
                0.0
            };
            let out = self.0.plane.vm_store.patch(vm_id, |r| {
                let mut p = r
                    .get("policy")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                p.set("maxRpm", v);
                p.set("rpmOverride", false);
                r.set("policy", p);
                r.set("updated_at", vm2_slot::util::iso_from_ms((self.0.now)()));
                vm2_slot::vm_file::Patch::Mutated
            });
            if let Ok(Some(obj)) = out {
                let _ = vm2_slot::lifecycle::VmPgMirror::upsert(self.0.plane.mirror.as_ref(), &obj)
                    .await;
            }
        })
    }

    fn sync_scheduler<'a>(&'a self, reason: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            (self.0.on_resync)(reason);
            Ok(())
        })
    }

    fn log(&self, line: &str) {
        tracing::info!("[warmup] {line}");
    }

    fn warn(&self, payload: Value) {
        tracing::warn!(target: "warmup", "{payload}");
    }
}

async fn count(
    store: &vm2_store::Store,
    sql: &str,
    vm_id: &str,
    since: &str,
) -> Result<f64, String> {
    let c = store.db().heavy().await.map_err(|e| e.to_string())?;
    let row = c
        .query_one(sql, &[&vm_id, &since])
        .await
        .map_err(|e| e.to_string())?;
    Ok(row.get::<_, i64>(0) as f64)
}

// ---- test schedule -----------------------------------------------------------------------------

/// The `vm_test_schedule*` settings rows in memory, written through to PG in order.
pub struct ScheduleRows {
    rows: Mutex<BTreeMap<String, Value>>,
    tx: tokio::sync::mpsc::UnboundedSender<(String, Option<Value>)>,
}

impl ScheduleRows {
    pub async fn load(store: &vm2_store::Store) -> Arc<Self> {
        let all = store.settings().all().await.unwrap_or_default();
        let rows: BTreeMap<String, Value> = all
            .into_iter()
            .filter(|(k, _)| {
                k.starts_with(vm2_monitors::test_schedule::VM_TEST_SCHEDULE_PREFIX)
                    || k.starts_with(vm2_monitors::test_schedule::VM_TEST_RENEW_CLAIM_PREFIX)
                    || k == vm2_monitors::test_schedule::VM_TEST_SCHEDULE_DEFAULT_KEY
            })
            .collect();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Option<Value>)>();
        let repo_store = store.clone();
        tokio::spawn(async move {
            let repo = repo_store.settings();
            while let Some((k, v)) = rx.recv().await {
                let r = match v {
                    Some(v) => repo.set(&k, &v).await.map(|_| ()),
                    None => repo.remove(&k).await,
                };
                if let Err(e) = r {
                    tracing::warn!(key = %k, error = %e, "[vm-test-schedule] settings write failed");
                }
            }
        });
        Arc::new(Self {
            rows: Mutex::new(rows),
            tx,
        })
    }
}

impl vm2_monitors::test_schedule::ScheduleSettings for ScheduleRows {
    fn get(&self, key: &str) -> Option<Value> {
        self.rows.lock().get(key).cloned()
    }

    fn set(&self, key: &str, value: &Value) {
        self.rows.lock().insert(key.to_owned(), value.clone());
        let _ = self.tx.send((key.to_owned(), Some(value.clone())));
    }

    fn remove(&self, key: &str) {
        self.rows.lock().remove(key);
        let _ = self.tx.send((key.to_owned(), None));
    }

    fn all(&self) -> Vec<(String, Value)> {
        self.rows
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

pub struct ScheduleWorldImpl(pub Shared);

impl vm2_monitors::test_schedule::ScheduleWorld for ScheduleWorldImpl {
    fn list(&self) -> Vec<Value> {
        self.0.records()
    }

    fn run_test<'a>(&'a self, vm_id: &'a str, params: Value) -> BoxFut<'a, Result<Value, Value>> {
        Box::pin(async move {
            let model = params.get("model").and_then(Value::as_str).unwrap_or("");
            let prompt = params.get("prompt").and_then(Value::as_str).unwrap_or("");
            Ok(self
                .0
                .test_chat(
                    vm_id,
                    TestArgs {
                        model,
                        prompt,
                        max_tokens: params.get("max_tokens"),
                        reasoning_effort: params.get("reasoning_effort").and_then(Value::as_str),
                        timeout_ms: None,
                        extra: &[],
                        require_codex_terminal: params
                            .get("requireCodexTerminal")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        extra_input_content: None,
                        skip_model_policy_check: false,
                        max_text_chars: None,
                    },
                )
                .await)
        })
    }

    fn window_state(&self, vm_id: &str) -> Option<Result<Value, ()>> {
        let Some(vm) = self.0.record(vm_id) else {
            return Some(Ok(
                json!({ "hasCredential": false, "schedulable": false, "windowLive": false }),
            ));
        };
        let accounts: Vec<Value> = self.0.account_of(&vm).into_iter().collect();
        Some(Ok(vm2_monitors::test_schedule::preheat_window_state(
            &vm,
            &accounts,
            (self.0.now)() as f64,
        )))
    }

    fn next_window_end(&self, vm_id: &str) -> Option<Result<Value, ()>> {
        let Some(vm) = self.0.record(vm_id) else {
            return Some(Ok(Value::Null));
        };
        let accounts: Vec<Value> = self.0.account_of(&vm).into_iter().collect();
        Some(Ok(vm2_monitors::test_schedule::preheat_next_window_end(
            &vm, &accounts,
        )
        .map_or(Value::Null, vm2_monitors::js::num)))
    }

    fn renew_episode_key(&self, vm_id: &str) -> Value {
        let Some(vm) = self.0.record(vm_id) else {
            return Value::Null;
        };
        let accounts: Vec<Value> = self.0.account_of(&vm).into_iter().collect();
        vm2_monitors::test_schedule::preheat_renew_episode_key(&vm, &accounts)
    }

    fn renew_gate_skip(&self, event: Value) {
        tracing::debug!("[vm-test-renew-gate-skip] {event}");
    }

    fn default_test_model(&self, codex: bool) -> Option<String> {
        if codex {
            let gpt = self.0.gpt_policy.policy();
            return vm2_monitors::test_chat::default_gpt_test_model(&gpt);
        }
        vm2_monitors::test_chat::default_test_model(&self.0.policy.claude.load())
    }

    fn has_window_end(&self) -> bool {
        true
    }

    fn new_revision(&self) -> String {
        vm2_panel::jscompat_local::random_uuid()
    }
}

// ---- health probe ------------------------------------------------------------------------------

pub struct HealthWorldImpl {
    pub shared: Shared,
    /// Live Claude model policy snapshot (`PolicyStore::claude`).
    pub policy: Arc<vm2_catalog::Live<ModelPolicy>>,
}

impl vm2_monitors::health_probe::HealthWorld for HealthWorldImpl {
    fn list_targets(&self) -> Vec<Value> {
        self.shared
            .records()
            .into_iter()
            .map(|mut vm| {
                if let Some(acc) = self.shared.account_of(&vm) {
                    if let Some(m) = vm.as_object_mut() {
                        m.insert(
                            "cooldown_until".into(),
                            acc.get("cooldown_until")
                                .filter(|v| !v.is_null())
                                .cloned()
                                .unwrap_or(json!(0)),
                        );
                        m.insert(
                            "cooldown_reason".into(),
                            acc.get("cooldown_reason").cloned().unwrap_or(Value::Null),
                        );
                        m.insert("_account".into(), acc);
                    }
                }
                vm
            })
            .collect()
    }

    fn fable_requires_max(&self) -> bool {
        vm2_core::routing::vendors::scheduler(&(self.shared.routing)(), "anthropic")
            .and_then(|policy| policy.get("fable_requires_max"))
            != Some(&Value::Bool(false))
    }

    fn run_chat<'a>(&'a self, vm: &'a Value, real: &'a Value) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            Ok(self
                .shared
                .test_chat(
                    id,
                    TestArgs {
                        model: real.get("model").and_then(Value::as_str).unwrap_or(""),
                        prompt: real.get("prompt").and_then(Value::as_str).unwrap_or(""),
                        max_tokens: real.get("max_tokens"),
                        reasoning_effort: None,
                        timeout_ms: real.get("timeout_ms"),
                        extra: &[(vm2_monitors::health_probe::HEALTH_REAL_HEADER, "1")],
                        require_codex_terminal: false,
                        extra_input_content: None,
                        skip_model_policy_check: false,
                        max_text_chars: None,
                    },
                )
                .await)
        })
    }

    fn policy(&self) -> Arc<ModelPolicy> {
        self.policy.load()
    }

    fn gpt_models(&self) -> Vec<Value> {
        self.shared
            .gpt_policy
            .models()
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
}

/// Inputs of [`build`].
pub struct MonitorInputs {
    pub plane: Arc<SlotPlane>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub loopback_router: Router,
    pub api_key: String,
    pub quota: Arc<AccountQuotaBook>,
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
    pub store: vm2_store::Store,
    pub policy: Arc<PolicyStore>,
    pub gpt_policy: Arc<GptPolicyCache>,
    pub data_dir: PathBuf,
    pub http_client: reqwest::Client,
}

/// The three monitors (`warmup`, `schedule`, `health`) and the shared loopback runner.
pub struct Monitors {
    pub warmup: Arc<vm2_monitors::warmup::WarmupMonitor>,
    pub schedule: Arc<vm2_monitors::test_schedule::VmTestScheduleRunner>,
    pub health: Arc<vm2_monitors::health_probe::HealthProbeMonitor>,
    /// Shared `runVmTestChat` / `count_tokens_loopback` runner backing panel slot routes.
    pub shared: Shared,
}

pub async fn build(i: MonitorInputs) -> Monitors {
    let now: Arc<dyn Fn() -> i64 + Send + Sync> =
        Arc::new(|| vm2_jscompat::time::now_millis() as i64);
    let claude_policy = i.policy.claude.clone();
    let shared = Shared {
        plane: i.plane,
        routing: i.routing.clone(),
        chat: Arc::new(InProcessChat {
            router: i.loopback_router,
        }),
        api_key: i.api_key,
        quota: i.quota,
        engine: i.engine,
        on_resync: i.on_resync,
        store: i.store.clone(),
        policy: i.policy,
        gpt_policy: i.gpt_policy,
        data_dir: i.data_dir,
        http_client: i.http_client,
        now: now.clone(),
    };
    let doc = (i.routing)();
    let warmup = vm2_monitors::warmup::WarmupMonitor::new(
        Arc::new(WarmupWorldImpl(shared.clone())),
        doc.get("warmup"),
        now.clone(),
    );
    let rows = ScheduleRows::load(&i.store).await;
    let schedule = vm2_monitors::test_schedule::VmTestScheduleRunner::new(
        rows,
        Arc::new(ScheduleWorldImpl(shared.clone())),
        now.clone(),
    );
    let health = vm2_monitors::health_probe::HealthProbeMonitor::new(
        Arc::new(HealthWorldImpl {
            shared: shared.clone(),
            policy: claude_policy,
        }),
        doc.get("health_probe"),
        now,
    );
    Monitors {
        warmup,
        schedule,
        health,
        shared,
    }
}

/// Panel test-schedule and health-probe routes backed by [`Monitors`] + live catalogs.
pub struct PanelMonitors {
    pub monitors: Arc<Monitors>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub policy: Arc<PolicyStore>,
    pub gpt_policy: Arc<GptPolicyCache>,
}

fn ops_err(
    e: vm2_monitors::test_schedule::ScheduleError,
) -> vm2_panel::handlers::slots::ops::OpsError {
    vm2_panel::handlers::slots::ops::OpsError {
        status: e.status,
        code: e.code,
        message: e.message,
    }
}

fn catalog_items_from_policy_list(list: &Value, default_family: &str) -> Vec<Value> {
    let Some(arr) = list.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for item in arr {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.as_str())
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || item.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        let key = id.to_ascii_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let label = item
            .get("display_name")
            .or_else(|| item.get("label"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let family = item
            .get("family")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_family);
        out.push(json!({
            "id": id,
            "label": label,
            "family": family,
        }));
    }
    out
}

#[async_trait::async_trait]
impl vm2_panel::handlers::slots::ops::MonitorRuntime for PanelMonitors {
    fn routing(&self) -> Value {
        (self.routing)()
    }

    fn test_schedule_get(&self, vm_id: &str) -> Value {
        self.monitors.schedule.get(vm_id)
    }

    fn test_schedule_save(
        &self,
        vm_id: &str,
        body: &Value,
    ) -> Result<Value, vm2_panel::handlers::slots::ops::OpsError> {
        self.monitors.schedule.save(vm_id, body).map_err(ops_err)
    }

    fn test_schedule_remove(&self, vm_id: &str) {
        self.monitors.schedule.remove(vm_id);
    }

    fn test_schedule_default(&self) -> Value {
        self.monitors.schedule.get_default_template()
    }

    fn test_schedule_save_default(
        &self,
        schedule: &Value,
    ) -> Result<Value, vm2_panel::handlers::slots::ops::OpsError> {
        self.monitors
            .schedule
            .save_default_template(schedule)
            .map_err(ops_err)
    }

    fn test_schedule_clear_default(&self) {
        self.monitors.schedule.clear_default_template();
    }

    fn test_schedule_sync(
        &self,
        body: &Value,
    ) -> Result<Value, vm2_panel::handlers::slots::ops::OpsError> {
        self.monitors.schedule.sync_schedules(body).map_err(ops_err)
    }

    fn health_monitor_config(&self) -> Option<Value> {
        Some(self.monitors.health.config())
    }

    fn health_monitor_snapshot(&self) -> Option<Value> {
        Some(self.monitors.health.snapshot("anthropic", ""))
    }

    fn health_monitor_snapshots(&self) -> Option<Value> {
        Some(self.monitors.health.snapshots())
    }

    async fn health_monitor_run(&self, platform: &str, model: Option<&str>) -> Value {
        self.monitors
            .health
            .run_real_probe(platform, model.unwrap_or(""))
            .await
    }

    async fn platform_catalog(&self) -> Value {
        let policy = self.monitors.health.world.policy();
        let openai = catalog_items_from_policy_list(&self.gpt_policy.models(), "codex");
        let google = catalog_items_from_policy_list(&self.policy.gemini_models(), "gemini");
        json!({
            "anthropic": vm2_monitors::health_probe::anthropic_catalog(&policy),
            "openai": openai,
            "google": google,
        })
    }
}

/// Late-bound monitors holder attached to `SlotsService.monitor_runtime` and `ProcessRoutingHooks`.
#[derive(Default)]
pub struct LateMonitors {
    inner: std::sync::OnceLock<Arc<PanelMonitors>>,
}

impl LateMonitors {
    pub fn attach(&self, m: Arc<PanelMonitors>) {
        let _ = self.inner.set(m);
    }

    pub fn get(&self) -> Option<&Arc<PanelMonitors>> {
        self.inner.get()
    }
}

fn not_ready() -> vm2_panel::handlers::slots::ops::OpsError {
    vm2_panel::handlers::slots::ops::OpsError {
        status: 503,
        code: "monitors_unavailable".into(),
        message: "background monitors are not assembled yet".into(),
    }
}

#[async_trait::async_trait]
impl vm2_panel::routing::RoutingHooks for LateMonitors {
    fn health_probe(&self, cfg: &Value) {
        if let Some(m) = self.get() {
            m.monitors.health.set_config(Some(cfg));
        }
    }

    fn warmup(&self, cfg: &Value) {
        if let Some(m) = self.get() {
            m.monitors.warmup.set_config(Some(cfg));
        }
    }
}

#[async_trait::async_trait]
impl vm2_panel::handlers::slots::ops::MonitorRuntime for LateMonitors {
    fn routing(&self) -> Value {
        self.get().map(|m| (m.routing)()).unwrap_or(Value::Null)
    }

    fn test_schedule_get(&self, vm_id: &str) -> Value {
        self.get()
            .map_or(Value::Null, |m| m.test_schedule_get(vm_id))
    }

    fn test_schedule_save(
        &self,
        vm_id: &str,
        body: &Value,
    ) -> Result<Value, vm2_panel::handlers::slots::ops::OpsError> {
        self.get()
            .ok_or_else(not_ready)?
            .test_schedule_save(vm_id, body)
    }

    fn test_schedule_remove(&self, vm_id: &str) {
        if let Some(m) = self.get() {
            m.test_schedule_remove(vm_id);
        }
    }

    fn test_schedule_default(&self) -> Value {
        self.get()
            .map_or(Value::Null, |m| m.test_schedule_default())
    }

    fn test_schedule_save_default(
        &self,
        schedule: &Value,
    ) -> Result<Value, vm2_panel::handlers::slots::ops::OpsError> {
        self.get()
            .ok_or_else(not_ready)?
            .test_schedule_save_default(schedule)
    }

    fn test_schedule_clear_default(&self) {
        if let Some(m) = self.get() {
            m.test_schedule_clear_default();
        }
    }

    fn test_schedule_sync(
        &self,
        body: &Value,
    ) -> Result<Value, vm2_panel::handlers::slots::ops::OpsError> {
        self.get().ok_or_else(not_ready)?.test_schedule_sync(body)
    }

    fn health_monitor_config(&self) -> Option<Value> {
        self.get().and_then(|m| m.health_monitor_config())
    }

    fn health_monitor_snapshot(&self) -> Option<Value> {
        self.get().and_then(|m| m.health_monitor_snapshot())
    }

    fn health_monitor_snapshots(&self) -> Option<Value> {
        self.get().and_then(|m| m.health_monitor_snapshots())
    }

    async fn health_monitor_run(&self, platform: &str, model: Option<&str>) -> Value {
        match self.get() {
            Some(m) => m.health_monitor_run(platform, model).await,
            None => Value::Null,
        }
    }

    async fn platform_catalog(&self) -> Value {
        match self.get() {
            Some(m) => m.platform_catalog().await,
            None => json!({ "anthropic": [], "openai": [], "google": [] }),
        }
    }
}
