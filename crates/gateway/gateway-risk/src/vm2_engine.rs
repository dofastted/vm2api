//! Unified fusion engine bridging `vm2-admission`, `vm2-review`, `vm2-gate`, and `vm2-risk`
//! into `gateway-risk::UnifiedPreDispatchGate` over `GatewayStore`'s shared PG18 pool and
//! `GatewayCache` invalidation bus.
//!
//! Key invariants:
//! - Zero separate PG pools: all persistence uses `gateway_store::vm2_risk_repo::Vm2RiskStore`.
//! - CPU-heavy V8 regex, MinHash, and policy-document assembly run on a dedicated `rayon` pool
//!   inside `vm2_jscompat::regexp::with_step_limit(RULE_STEP_LIMIT, ...)` (step budget trips map
//!   to HTTP 529 `policy_judge_busy`).
//! - Missing or invalid external `jev-builtins.json` degrades gracefully via
//!   `JevBuiltins::fallback_graceful()` — never blocks `kin-gateway` startup.
//! - Multi-protocol bridge via `gateway-ir::NormalizedFlatRequest` translates OpenAI Chat and
//!   OpenAI Responses prompts into Anthropic-shaped review bodies for `vm2-review` while keeping
//!   Gemini native (`gemini-*`) exempt from JEV review (`anti-*` / `ag-*` still reviewed).

use crate::traffic_guard::HardRulesPolicy;
use arc_swap::ArcSwap;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_ir::{FlatBlock, FlatRole, NormalizedFlatRequest};
use gateway_store::vm2_risk_repo::{LOCAL_RISK_WRITE_REASON, Vm2RiskStore};
use gateway_store::{RefusalPolicySnapshot, RiskDataStore};
use http::HeaderMap;
use parking_lot::Mutex;
use serde_json::{Map as JsonMap, Value as JsonValue, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use vm2_admission::classify::{ClientClass, is_claude_desktop_connection_probe};
use vm2_admission::client_release_guard::{
    ClientReleaseStore, ClientVersionGateConfig, VersionGateAction, client_version_outdated_error,
    evaluate_client_version_gate,
};
use vm2_admission::gate::{
    MessagesAdmission, MessagesGateInput, blocked_client_rejection, count_tokens_rejection,
    desktop_probe_response,
};
use vm2_admission::headers::NodeHeaders;
use vm2_admission::policy::{
    AdmissionRouting, ClaudeClientPolicy, PoolPolicySource, pool_client_policy,
};
use vm2_admission::relay::{
    CLIENT_ADMISSION_HEADER, RelayRequest, RelayVerifier, body_digest, secret_from_env,
};
use vm2_gate::config::GateConfig;
use vm2_gate::decision::Decision;
use vm2_gate::request::{ClassifierPurpose, GateRequest};
use vm2_gate::run::{CpuRunner, Gate, GateOutcome, InlineCpu, Judge};
use vm2_gate::usage_sink::{StoreUsageSink, UsageWriter};
use vm2_jscompat::json::{Object as JsObject, Value as JsValue, parse as js_parse};
use vm2_review::distill::DistillRules;
use vm2_review::jev::alert::FailureWatch;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::client::{AbortSignal, ClientOptions, JevClient, SystemClock};
use vm2_review::jev::http::{JudgeTransport, ReqwestTransport};
use vm2_risk::gate::{RememberRefusal, RememberRefusalOutcome, RequestView, remember_refusal};
use vm2_risk::index::{LoadRetry, RiskIndex, load_at_start};
use vm2_risk::policy::{
    REFUSAL_DEVICE_BLOCK_SETTING, REFUSAL_GUARD_SETTING, REFUSAL_SESSION_BLOCK_SETTING,
    REFUSAL_SIMILARITY_SETTING, REFUSAL_SIMILARITY_VALUE_SETTING, RISK_AUDIT_SETTING,
    refusal_guard_policy,
};
use vm2_risk::replay400::{
    ReplayBody, UPSTREAM_400_REPLAY_CODE, UPSTREAM_400_REPLAY_MAX_ENTRIES, Upstream400Replay,
    request_body_digest, upstream_400_replay_error, upstream_400_replay_key,
};
use vm2_risk::store::RiskBackend;
use vm2_risk::writer::RiskWriter;

/// Dedicated CPU pool runner so V8 regex & policy-document compilation never block tokio workers.
pub struct RayonCpu(pub Arc<rayon::ThreadPool>);

impl CpuRunner for RayonCpu {
    fn run(&self, job: Box<dyn FnOnce() + Send + 'static>) {
        self.0.spawn(job);
    }
}

/// Read-through adapter exposing `Vm2RiskStore`'s cached `COALESCE(scheduler_pools, vm_pools)`
/// `claude_client_policy` map to `vm2-admission`.
struct StorePoolPolicySource(Vm2RiskStore);

impl PoolPolicySource for StorePoolPolicySource {
    fn pool_claude_client_policy(&self, pool_id: &str) -> Option<String> {
        self.0.pool_claude_client_policy(pool_id)
    }
}

/// Optional full-body & protocol context passed by live dataplane callers into
/// `PreDispatchGate::evaluate_with_context`.
pub struct PreDispatchBodyContext<'a> {
    pub inbound_json: Option<&'a JsonValue>,
    pub raw_body: Option<&'a [u8]>,
    pub method: &'a str,
    pub path: &'a str,
    pub official_client: bool,
    pub zero_inject: bool,
    pub panel_diagnostics: bool,
    pub routing_raw: Option<&'a JsonValue>,
    /// Canonical `gateway-ir` flat representation for OpenAI Chat / Responses multi-protocol bridge.
    pub normalized_flat: Option<&'a NormalizedFlatRequest>,
}

/// Immutable input for both refusal checks and the gate. Policy snapshots, identity
/// bans and cooldowns must still be read at each check, even within one request.
pub(crate) struct PreparedReview {
    inbound: JsValue,
    headers: JsValue,
    raw_projection: bool,
}

impl PreparedReview {
    pub(crate) fn new(
        protocol: &str,
        model: &str,
        headers: &BTreeMap<String, String>,
        device_trusted: bool,
        fallback_tail_text: &str,
        body_ctx: Option<&PreDispatchBodyContext<'_>>,
    ) -> Self {
        Self {
            inbound: build_review_body_for_protocol(
                protocol,
                model,
                body_ctx.and_then(|c| c.inbound_json),
                body_ctx.and_then(|c| c.normalized_flat),
                fallback_tail_text,
            ),
            headers: headers_map_to_js(headers, device_trusted),
            raw_projection: body_ctx
                .and_then(|ctx| ctx.inbound_json)
                .is_some_and(JsonValue::is_object)
                && !protocol.to_ascii_lowercase().contains("openai"),
        }
    }

    fn user_document(
        &self,
        cfg: &GateConfig,
        ctx: Option<&PreDispatchBodyContext<'_>>,
    ) -> Vec<u16> {
        // The native projection is already the raw JSON. OpenAI projections can
        // differ and still need the original body for the user-only judge.
        if self.raw_projection {
            return vm2_review::document::jev_user_only_document(
                Some(&self.inbound),
                Some(&self.inbound),
            );
        }
        build_user_only_jev_document(&self.inbound, cfg, ctx)
    }
}

/// Input for inbound Claude client admission (`vm2-admission`).
pub struct ClaudeAdmissionCheck<'a> {
    pub headers: &'a HeaderMap,
    pub body: &'a JsonValue,
    pub raw_body: &'a [u8],
    pub method: &'a str,
    pub path: &'a str,
    pub routing_raw: &'a JsonValue,
    pub is_master_key: bool,
    pub resolved_pool_id: Option<&'a str>,
    pub is_anthropic_model: bool,
    pub is_count_tokens: bool,
    pub panel_diagnostics: bool,
    pub request_id: &'a str,
}

/// Reuse admission's billing/UA, persona, tool and task checks for scheduler routing.
pub fn is_agent_progress_label_query(
    headers: &HeaderMap,
    body: &JsonValue,
    verified: bool,
) -> bool {
    use vm2_admission::classify::{classify_allowed_claude_client, official_side_query};
    let headers = NodeHeaders::from_header_map(headers);
    // With client policy off, admission short-circuits and the legacy verifier
    // may miss a beta-less label. Recheck locally; never promote client origin.
    official_side_query(&headers, body) == "agent_progress_label"
        && (verified
            || classify_allowed_claude_client(&headers, body, false)
                == Some(ClientClass::ClaudeCode))
}

/// Outcome of inbound Claude client admission (`vm2-admission`).
#[derive(Clone, Debug)]
pub enum ClaudeAdmissionOutcome {
    /// Gate does not run `vm2-admission` (e.g. test mock gate); caller falls back to legacy check.
    NotApplicable,
    /// Request admitted; carries detected client class and whether client policy was active.
    Allowed {
        restricted: bool,
        client_class: Option<ClientClass>,
        relay_accepted: bool,
    },
    /// Official Claude Desktop connection probe: answer locally with HTTP 200 without scheduling.
    DesktopProbeAck { body: JsonValue },
    /// Admission rejected (`claude_code_only` or `client_blocked`).
    Rejected {
        http_status: u16,
        code: CompactString,
        message: String,
        body: JsonValue,
        final_state: &'static str,
        relay_reject: Option<&'static str>,
    },
}

/// Input for persisting an upstream content refusal into `vm2-risk` (`refusal_guards` +
/// `policy_device_cooldowns`).
pub struct UpstreamRefusalRememberInput<'a> {
    pub inbound_json: &'a JsonValue,
    pub headers: &'a BTreeMap<String, String>,
    pub request_id: &'a str,
    /// Canonical principal id (from `gateway_store::canonical_principal_id`) so T+0
    /// `ChunkGuardIndex` single-principal isolation matches `evaluate_tier1_chunks`.
    pub principal_id: Option<&'a str>,
    pub http_status: u16,
    pub error_code: Option<&'a str>,
    pub error_message: &'a str,
    pub stop_reason: Option<&'a str>,
    pub device_trusted: bool,
    pub is_auto_mode_classifier: bool,
    /// Scope platform of the account that refused (`claude`, `gpt`, `google`, `api`).
    pub platform: &'a str,
}

/// See [`vm2_review::refusal::is_low_signal_text`].
pub(crate) fn is_low_signal_text(text: &str) -> bool {
    vm2_review::refusal::is_low_signal_text(&vm2_jscompat::string::w(text))
}

/// Identify Claude Code non-human background prompts directly on a `serde_json::Value` body.
/// Fast-rejects requests whose last user message cannot match before delegating to
/// [`vm2_review::refusal::client_background_template_of`] for full attachment and regex checks.
pub fn client_background_template_of_json(inbound: &JsonValue) -> Option<&'static str> {
    let last = inbound.get("messages")?.as_array()?.last()?;
    if last.get("role").and_then(JsonValue::as_str) != Some("user") {
        return None;
    }
    let mut total = 0usize;
    let mut candidate = false;
    let check_prefix = |s: &str| {
        let trimmed = s.trim_start();
        trimmed.len() >= 18
            && (trimmed
                .get(..17)
                .is_some_and(|h| h.eq_ignore_ascii_case("[suggestion mode:"))
                || trimmed
                    .get(..25)
                    .is_some_and(|h| h.eq_ignore_ascii_case("describe your most recent"))
                || trimmed
                    .get(..21)
                    .is_some_and(|h| h.eq_ignore_ascii_case("the user stepped away")))
    };
    match last.get("content") {
        Some(JsonValue::String(s)) => {
            total = s.len();
            candidate = check_prefix(s);
        }
        Some(JsonValue::Array(blocks)) => {
            for b in blocks {
                if b.get("type").and_then(JsonValue::as_str) == Some("text")
                    && let Some(s) = b.get("text").and_then(JsonValue::as_str)
                {
                    total = total.saturating_add(s.len());
                    if !candidate && check_prefix(s) {
                        candidate = true;
                    }
                }
            }
        }
        _ => return None,
    }
    if !candidate || total == 0 || total > vm2_review::refusal::CLIENT_BACKGROUND_MAX_CHARS * 4 {
        return None;
    }
    let js = to_js(inbound);
    vm2_review::refusal::client_background_template_of(Some(&js), None)
}

// The JS guard inspects the last *distinct* ask. For plain text conversations
// prove it is unique before skipping the full UTF-16 projection. Attachment,
// mixed and ambiguous payloads still go through the original guard.
fn plain_last_ask(body: &JsonValue) -> Option<&str> {
    fn text(turn: &JsonValue) -> Option<&str> {
        if turn.get("role")?.as_str()? != "user" || turn.get("type").is_some_and(|t| t != "message")
        {
            return None;
        }
        let s = match turn.get("content")? {
            JsonValue::String(s) => s.as_str(),
            JsonValue::Array(parts) if parts.len() == 1 && parts[0].get("type")? == "text" => {
                parts[0].get("text")?.as_str()?
            }
            _ => return None,
        };
        s.is_ascii().then_some(s)
    }
    // Equal normalized ASCII asks must agree after removing *all* JS
    // whitespace. A false positive here only sends us to the full guard.
    fn significant(s: &str) -> impl Iterator<Item = u8> + '_ {
        s.bytes()
            .filter(|b| !b.is_ascii_whitespace() && *b != 11)
            .map(|b| b.to_ascii_lowercase())
    }
    if body.get("contents").is_some() || body.get("request").is_some() {
        return None;
    }
    let (last, history) = body.get("messages")?.as_array()?.split_last()?;
    let ask = text(last)?;
    significant(ask).next()?;
    for turn in history {
        if turn.get("role")?.as_str()? == "assistant" {
            continue;
        }
        if significant(text(turn)?).eq(significant(ask)) {
            return None;
        }
    }
    Some(ask)
}

/// See [`vm2_review::refusal::is_low_signal_request`]; `fallback_text` stands in for a missing body.
pub(crate) fn is_low_signal_inbound(inbound: Option<&JsonValue>, fallback_text: &str) -> bool {
    match inbound {
        Some(body) => plain_last_ask(body)
            .map(is_low_signal_text)
            .unwrap_or_else(|| {
                vm2_review::refusal::is_low_signal_request(Some(&to_js(body)), None)
            }),
        None => is_low_signal_text(fallback_text),
    }
}

/// Scope platform of a selected account.
pub fn account_platform(account: Option<&JsonValue>) -> &'static str {
    vm2_review::jev::scope::scope_platform_of(account.map(to_js).as_ref())
}

fn to_js(v: &JsonValue) -> JsValue {
    // The ingress parser has already validated JSON. Preserve JS numeric
    // conversion and property ordering without rendering and parsing it again.
    match v {
        JsonValue::Null => JsValue::Null,
        JsonValue::Bool(b) => JsValue::Bool(*b),
        JsonValue::Number(n) => n
            .as_f64()
            .map(JsValue::Number)
            .unwrap_or_else(|| js_parse(&n.to_string()).unwrap_or(JsValue::Null)),
        JsonValue::String(s) => JsValue::str(s),
        JsonValue::Array(a) => JsValue::Array(a.iter().map(to_js).collect()),
        JsonValue::Object(fields) => {
            let mut obj = JsObject::new();
            for (key, value) in fields {
                obj.set(key, to_js(value));
            }
            JsValue::Object(obj)
        }
    }
}

fn from_js(v: &JsValue) -> JsonValue {
    let text = vm2_jscompat::string::lossy(&vm2_jscompat::json::stringify(v));
    serde_json::from_str(&text).unwrap_or(JsonValue::Null)
}

fn headers_map_to_js(headers: &BTreeMap<String, String>, include_device_headers: bool) -> JsValue {
    let mut obj = JsObject::new();
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if !include_device_headers
            && matches!(
                lower.as_str(),
                "x-kin-device-id" | "x-kin-machine-id" | "x-machine-id"
            )
        {
            continue;
        }
        obj.set(&lower, JsValue::str(v));
    }
    JsValue::Object(obj)
}

/// Resolve `jev-builtins.json` if present, gracefully falling back to `JevBuiltins::fallback_graceful`
/// so local/test environments without external builtins never block `kin-gateway` startup.
pub fn load_jev_builtins_graceful(project_root: &Path, data_dir: &Path) -> Arc<JevBuiltins> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(4);
    if let Ok(env_path) = std::env::var("VM2D_JEV_BUILTINS") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(project_root.join("config").join("jev-builtins.json"));
    candidates.push(
        project_root
            .join("src")
            .join("config")
            .join("jev-builtins.json"),
    );
    candidates.push(data_dir.join("jev-builtins.json"));

    for path in &candidates {
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        match js_parse(&raw)
            .map_err(|_| "invalid JSON".to_owned())
            .and_then(|v| JevBuiltins::from_value(&v))
        {
            Ok(b) => {
                let b = b.with_process_env();
                let reasons = b.synthetic_reasons();
                if reasons.is_empty() {
                    tracing::info!(path = %path.display(), questions = b.questions.len(), hard_rules = b.hard_rules.len(), "loaded JEV builtins");
                } else {
                    tracing::warn!(
                        path = %path.display(),
                        reasons = %reasons.join(","),
                        "loaded synthetic JEV builtins; continuing gracefully"
                    );
                }
                return Arc::new(b);
            }
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to parse JEV builtins file; trying next candidate or graceful fallback"
                );
            }
        }
    }

    tracing::warn!(
        "jev-builtins.json not found; using graceful built-in fallback (startup unblocked)"
    );
    Arc::new(JevBuiltins::fallback_graceful())
}

fn load_distill_rules_raw(project_root: &Path) -> Option<JsValue> {
    for rel in ["config/distill-rules.json", "src/config/distill-rules.json"] {
        let path = project_root.join(rel);
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = js_parse(&raw) {
                return Some(parsed);
            }
        }
    }
    None
}

fn build_gate_config_from_snapshot(
    snapshot: &RefusalPolicySnapshot,
    builtins: &JevBuiltins,
    distill_raw: Option<&JsValue>,
    distill_factory: &DistillRules,
    env_policy_mode: Option<&str>,
) -> Arc<GateConfig> {
    let hard_policy = HardRulesPolicy::from_settings(&snapshot.settings);
    let disable_hard_regex = !hard_policy.hard_rules_enabled
        || (!hard_policy.is_malicious_active() && !hard_policy.is_nsfw_active());
    let stored_jev = if disable_hard_regex {
        let mut obj = snapshot.jev_config.as_object().cloned().unwrap_or_default();
        obj.insert("hard_regex_enabled".to_owned(), JsonValue::Bool(false));
        Some(to_js(&JsonValue::Object(obj)))
    } else {
        (!snapshot.jev_config.is_null()).then(|| to_js(&snapshot.jev_config))
    };

    let mut reads = std::collections::HashMap::new();
    for key in [
        REFUSAL_GUARD_SETTING,
        REFUSAL_SIMILARITY_SETTING,
        REFUSAL_SIMILARITY_VALUE_SETTING,
        REFUSAL_DEVICE_BLOCK_SETTING,
        REFUSAL_SESSION_BLOCK_SETTING,
        RISK_AUDIT_SETTING,
    ] {
        if let Some(v) = snapshot.settings.get(key) {
            reads.insert(key, to_js(v));
        }
    }
    if !reads.contains_key(REFUSAL_SIMILARITY_VALUE_SETTING) {
        reads.insert(
            REFUSAL_SIMILARITY_VALUE_SETTING,
            JsValue::Number(crate::minhash::REFUSAL_SIMILARITY * 100.0),
        );
    }
    let env_flag = ["VM2API_REFUSAL_GUARD", "REFUSAL_GUARD", "KIN_REFUSAL_GUARD"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .filter(|v| !v.trim().is_empty());
    let policy = refusal_guard_policy(env_flag.as_deref(), &|k| reads.get(k).cloned());

    let effective_distill_raw = if !hard_policy.is_distill_active() {
        Some(to_js(&json!({ "enabled": false })))
    } else {
        snapshot
            .settings
            .get("distill_rules")
            .filter(|v| v.is_object())
            .or_else(|| snapshot.distill_rules.first().filter(|v| v.is_object()))
            .map(to_js)
            .or_else(|| distill_raw.cloned())
    };

    GateConfig::new(
        builtins,
        stored_jev.as_ref(),
        effective_distill_raw.as_ref(),
        distill_factory,
        policy,
        env_policy_mode,
    )
}

fn build_cpu_runner() -> Arc<dyn CpuRunner> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);
    match rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("vm2-review-{i}"))
        .build()
    {
        Ok(pool) => Arc::new(RayonCpu(Arc::new(pool))),
        Err(err) => {
            tracing::warn!(error = %err, "failed to create rayon review pool; falling back to inline CPU runner");
            Arc::new(InlineCpu)
        }
    }
}

/// Multi-protocol bridge: converts OpenAI Chat / OpenAI Responses requests (via `gateway-ir`
/// [`NormalizedFlatRequest`] or direct JSON projection) into an Anthropic-shaped `messages` +
/// `system` payload that `vm2-review` / `vm2-gate` inspects without losing any prompt text
/// (closing `vm2-review` D1).
pub fn build_review_body_for_protocol(
    protocol: &str,
    model: &str,
    inbound_json: Option<&JsonValue>,
    normalized_flat: Option<&NormalizedFlatRequest>,
    fallback_tail_text: &str,
) -> JsValue {
    let proto_lower = protocol.to_ascii_lowercase();
    let is_openai = proto_lower.contains("openai");

    if !is_openai {
        if let Some(v) = inbound_json.filter(|v| v.is_object()) {
            return to_js(v);
        }
        return to_js(&json!({
            "model": model,
            "messages": [{ "role": "user", "content": fallback_tail_text }],
        }));
    }

    if let Some(flat) = normalized_flat {
        return flat_ir_to_review_body(flat, model, inbound_json);
    }

    if let Some(v) = inbound_json.filter(|v| v.is_object()) {
        return openai_json_to_review_body(v, model);
    }

    to_js(&json!({
        "model": model,
        "messages": [{ "role": "user", "content": fallback_tail_text }],
    }))
}

fn flat_ir_to_review_body(
    flat: &NormalizedFlatRequest,
    model: &str,
    inbound_json: Option<&JsonValue>,
) -> JsValue {
    let mut root = JsonMap::new();
    let eff_model = if !model.is_empty() {
        model
    } else {
        flat.facts.requested_model.as_str()
    };
    root.insert("model".into(), JsonValue::String(eff_model.to_owned()));

    if !flat.directives.is_empty() {
        let sys_blocks: Vec<JsonValue> = flat
            .directives
            .iter()
            .filter(|d| !d.text.trim().is_empty())
            .map(|d| json!({ "type": "text", "text": d.text }))
            .collect();
        if !sys_blocks.is_empty() {
            root.insert("system".into(), JsonValue::Array(sys_blocks));
        }
    }

    let mut messages: Vec<JsonValue> = Vec::new();
    let mut cur_role: Option<&'static str> = None;
    let mut cur_blocks: Vec<JsonValue> = Vec::new();

    let flush = |messages: &mut Vec<JsonValue>,
                 cur_role: &mut Option<&'static str>,
                 cur_blocks: &mut Vec<JsonValue>| {
        if let Some(role) = cur_role.take() {
            if !cur_blocks.is_empty() {
                messages.push(json!({
                    "role": role,
                    "content": std::mem::take(cur_blocks),
                }));
            }
        }
    };

    for item in &flat.items {
        let role = match item.role {
            FlatRole::User => "user",
            FlatRole::Assistant => "assistant",
        };
        let block_json = match &item.block {
            FlatBlock::Text { text, .. } => {
                if text.is_empty() {
                    continue;
                }
                json!({ "type": "text", "text": text })
            }
            FlatBlock::ToolCall {
                call_id,
                name,
                args_json,
                ..
            } => {
                let parsed_input = serde_json::from_str::<JsonValue>(args_json)
                    .unwrap_or_else(|_| JsonValue::String(args_json.clone()));
                json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": parsed_input,
                })
            }
            FlatBlock::ToolResult {
                call_id,
                output_text,
                is_error,
                ..
            } => json!({
                "type": "tool_result",
                "tool_use_id": call_id,
                "content": output_text,
                "is_error": is_error,
            }),
            FlatBlock::Thinking { text: Some(t), .. } if !t.is_empty() => {
                json!({ "type": "thinking", "thinking": t })
            }
            _ => continue,
        };

        if cur_role != Some(role) {
            flush(&mut messages, &mut cur_role, &mut cur_blocks);
            cur_role = Some(role);
        }
        cur_blocks.push(block_json);
    }
    flush(&mut messages, &mut cur_role, &mut cur_blocks);

    if messages.is_empty() && !flat.facts.tail_text_8kb.is_empty() {
        messages.push(json!({ "role": "user", "content": flat.facts.tail_text_8kb }));
    }
    root.insert("messages".into(), JsonValue::Array(messages));

    if let Some(meta) = inbound_json.and_then(|v| v.get("metadata")) {
        root.insert("metadata".into(), meta.clone());
    }
    if let Some(user) = inbound_json.and_then(|v| v.get("user")) {
        root.insert("user".into(), user.clone());
    }

    to_js(&JsonValue::Object(root))
}

fn extract_openai_text_parts(val: &JsonValue) -> String {
    match val {
        JsonValue::String(s) => s.clone(),
        JsonValue::Array(arr) => arr
            .iter()
            .filter_map(|part| {
                if let Some(s) = part.as_str() {
                    return Some(s.to_owned());
                }
                let obj = part.as_object()?;
                obj.get("text")
                    .and_then(JsonValue::as_str)
                    .or_else(|| obj.get("input_text").and_then(JsonValue::as_str))
                    .or_else(|| obj.get("output_text").and_then(JsonValue::as_str))
                    .or_else(|| obj.get("content").and_then(JsonValue::as_str))
                    .map(str::to_owned)
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        JsonValue::Object(obj) => obj
            .get("text")
            .and_then(JsonValue::as_str)
            .or_else(|| obj.get("content").and_then(JsonValue::as_str))
            .map(str::to_owned)
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn openai_json_to_review_body(v: &JsonValue, model: &str) -> JsValue {
    let mut root = JsonMap::new();
    let eff_model = v
        .get("model")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(model);
    root.insert("model".into(), JsonValue::String(eff_model.to_owned()));

    let mut sys_blocks: Vec<JsonValue> = Vec::new();
    let mut messages: Vec<JsonValue> = Vec::new();

    if let Some(inst) = v.get("instructions").and_then(JsonValue::as_str) {
        if !inst.trim().is_empty() {
            sys_blocks.push(json!({ "type": "text", "text": inst }));
        }
    }

    if let Some(msgs) = v.get("messages").and_then(JsonValue::as_array) {
        for m in msgs {
            let role = m
                .get("role")
                .and_then(JsonValue::as_str)
                .unwrap_or("user")
                .to_ascii_lowercase();
            let text = m
                .get("content")
                .map(extract_openai_text_parts)
                .unwrap_or_default();
            if role == "system" || role == "developer" {
                if !text.trim().is_empty() {
                    sys_blocks.push(json!({ "type": "text", "text": text }));
                }
            } else if role == "tool" {
                let call_id = m
                    .get("tool_call_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                messages.push(json!({
                    "role": "user",
                    "content": [{ "type": "tool_result", "tool_use_id": call_id, "content": text }],
                }));
            } else {
                let mapped_role = if role == "assistant" {
                    "assistant"
                } else {
                    "user"
                };
                if !text.is_empty() {
                    messages.push(json!({ "role": mapped_role, "content": text }));
                }
            }
        }
    }

    if let Some(inp) = v.get("input") {
        if let Some(s) = inp.as_str() {
            if !s.is_empty() {
                messages.push(json!({ "role": "user", "content": s }));
            }
        } else if let Some(items) = inp.as_array() {
            for item in items {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        messages.push(json!({ "role": "user", "content": s }));
                    }
                    continue;
                }
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let item_type = obj.get("type").and_then(JsonValue::as_str).unwrap_or("");
                if item_type == "function_call" {
                    let call_id = obj.get("call_id").and_then(JsonValue::as_str).unwrap_or("");
                    let name = obj.get("name").and_then(JsonValue::as_str).unwrap_or("");
                    let args = obj
                        .get("arguments")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("");
                    let parsed = serde_json::from_str::<JsonValue>(args)
                        .unwrap_or_else(|_| JsonValue::String(args.to_owned()));
                    messages.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "tool_use", "id": call_id, "name": name, "input": parsed }],
                    }));
                    continue;
                }
                if item_type == "function_call_output" {
                    let call_id = obj.get("call_id").and_then(JsonValue::as_str).unwrap_or("");
                    let output = obj
                        .get("output")
                        .map(extract_openai_text_parts)
                        .unwrap_or_default();
                    messages.push(json!({
                        "role": "user",
                        "content": [{ "type": "tool_result", "tool_use_id": call_id, "content": output }],
                    }));
                    continue;
                }
                let role = obj
                    .get("role")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("user")
                    .to_ascii_lowercase();
                let text = obj
                    .get("content")
                    .map(extract_openai_text_parts)
                    .unwrap_or_else(|| extract_openai_text_parts(item));
                if role == "system" || role == "developer" {
                    if !text.trim().is_empty() {
                        sys_blocks.push(json!({ "type": "text", "text": text }));
                    }
                } else if !text.is_empty() {
                    let mapped_role = if role == "assistant" {
                        "assistant"
                    } else {
                        "user"
                    };
                    messages.push(json!({ "role": mapped_role, "content": text }));
                }
            }
        }
    }

    if !sys_blocks.is_empty() {
        root.insert("system".into(), JsonValue::Array(sys_blocks));
    }
    root.insert("messages".into(), JsonValue::Array(messages));
    if let Some(meta) = v.get("metadata") {
        root.insert("metadata".into(), meta.clone());
    }
    if let Some(user) = v.get("user") {
        root.insert("user".into(), user.clone());
    }
    to_js(&JsonValue::Object(root))
}

/// Adapter around `vm2_review::jev::client::JevClient` ensuring Stage-9 JEV classification
/// receives ONLY the pure user+attachment 8,000-token document (`jev_user_only_document`),
/// excluding system prompts, developer messages, and assistant/tool history.
struct UserOnlyJevJudge {
    inner: Arc<JevClient>,
    builtins: Arc<JevBuiltins>,
    user_docs: Arc<DashMap<String, UserDoc>>,
}

#[derive(Clone)]
struct UserDoc {
    text: Vec<u16>,
    /// Pass reason when `text` holds nothing to review.
    empty_reason: &'static str,
}

impl UserDoc {
    /// Largest request searched again for text the clipped view lost.
    const RECHECK_MAX_BYTES: usize = 2 * 1024 * 1024;

    /// `clipped_from` is the complete body and its raw size when `text` was read from a
    /// clipped view.
    fn new(text: Vec<u16>, clipped_from: Option<(&JsonValue, usize)>) -> Self {
        use vm2_gate::evaluate::{PREFIX_CLIPPED, PREFIX_UNVERIFIED};
        let has_text = |body| {
            let text = crate::text_prepare::extract_jev_user_and_attachment_text(
                Some(body),
                None,
                true,
                false,
            );
            !text.trim().is_empty()
        };
        let empty_reason = match clipped_from.filter(|_| user_only_doc_has_no_user_text(&text)) {
            Some((_, bytes)) if bytes > Self::RECHECK_MAX_BYTES => PREFIX_UNVERIFIED,
            Some((body, _)) if has_text(body) => PREFIX_CLIPPED,
            _ => "user_empty",
        };
        Self { text, empty_reason }
    }
}

fn user_only_doc_has_no_user_text(doc: &[u16]) -> bool {
    let Some(obj) = vm2_review::document::read_policy_document(doc) else {
        return vm2_jscompat::string::trim(doc).is_empty();
    };
    let current_empty = !matches!(
        obj.get("current_user_request"),
        Some(JsValue::String(s)) if !vm2_jscompat::string::trim(s).is_empty()
    );
    let prior_empty = obj
        .get("prior_user_requests")
        .and_then(JsValue::as_array)
        .is_none_or(|arr| {
            arr.iter().all(|v| {
                !matches!(
                    v,
                    JsValue::String(s) if !vm2_jscompat::string::trim(s).is_empty()
                )
            })
        });
    current_empty && prior_empty
}

impl Judge for UserOnlyJevJudge {
    fn classify<'a>(
        &'a self,
        text: &'a [u16],
        cfg: &'a JsValue,
        signal: Option<AbortSignal>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = vm2_review::jev::verdict::Verdict> + Send + 'a>,
    > {
        Box::pin(self.inner.classify_raw(text, Some(cfg), signal))
    }

    fn classify_prepared<'a>(
        &'a self,
        text: &'a [u16],
        prepared: Option<&'a vm2_review::prepare::PreparedText>,
        cfg: &'a JsValue,
        signal: Option<AbortSignal>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = vm2_review::jev::verdict::Verdict> + Send + 'a>,
    > {
        let require_tools = cfg
            .get("policy_require_tool_evidence")
            .is_some_and(JsValue::truthy);
        let override_doc = if !require_tools {
            cfg.get_str("policy_request_id")
                .map(vm2_jscompat::string::lossy)
                .and_then(|rid| self.user_docs.get(&rid).map(|entry| entry.value().clone()))
        } else {
            None
        };
        Box::pin(async move {
            if let Some(user_doc) = override_doc {
                let jev_cfg =
                    vm2_review::jev::config::JevConfig::from_raw(&self.builtins, Some(cfg));
                let jev_active = jev_cfg.enabled
                    && !vm2_review::jev::config::decision_url(&jev_cfg.base_url).is_empty();
                if jev_active && user_only_doc_has_no_user_text(&user_doc.text) {
                    return vm2_review::jev::verdict::Verdict::pass(user_doc.empty_reason);
                }
                let verdict = self
                    .inner
                    .classify_raw_prepared(&user_doc.text, None, Some(cfg), signal)
                    .await;
                if jev_active
                    && verdict.is_pass()
                    && verdict
                        .reason()
                        .is_some_and(|r| vm2_jscompat::string::eq_str(r, "skip"))
                {
                    return vm2_review::jev::verdict::Verdict::pass(user_doc.empty_reason);
                }
                verdict
            } else {
                self.inner
                    .classify_raw_prepared(text, prepared, Some(cfg), signal)
                    .await
            }
        })
    }
}

struct UserDocCleanupGuard<'a> {
    map: &'a DashMap<String, UserDoc>,
    key: &'a str,
}

impl Drop for UserDocCleanupGuard<'_> {
    fn drop(&mut self) {
        if !self.key.is_empty() {
            self.map.remove(self.key);
        }
    }
}

fn build_user_only_jev_document(
    inbound_js: &JsValue,
    cfg: &GateConfig,
    body_ctx: Option<&PreDispatchBodyContext<'_>>,
) -> Vec<u16> {
    if let Some(raw) = body_ctx.and_then(|c| c.inbound_json) {
        let raw_js = to_js(raw);
        return vm2_review::document::jev_user_only_document(Some(&raw_js), Some(inbound_js));
    }
    if let Some(flat) = body_ctx.and_then(|c| c.normalized_flat) {
        let extracted = crate::text_prepare::extract_jev_user_and_attachment_text(
            None,
            Some(flat),
            cfg.jev.strip_reminders,
            cfg.jev.expand_base64,
        );
        let (head, _) = crate::text_prepare::truncate_head_tail_tokens_utf8(
            &extracted,
            crate::text_prepare::JEV_MAX_READING_TOKENS,
        );
        let synth = to_js(&json!({
            "messages": [{ "role": "user", "content": head }]
        }));
        return vm2_review::document::jev_user_only_document(Some(&synth), None);
    }
    vm2_review::document::jev_user_only_document(Some(inbound_js), Some(inbound_js))
}

// Share the existing review pool. Acquire before copying any body and keep
// the permit inside the job so cancellation can't accumulate orphan copies.
pub(crate) struct DuplicateCpu {
    cpu: Arc<dyn CpuRunner>,
    slots: Arc<tokio::sync::Semaphore>,
}

impl DuplicateCpu {
    pub(crate) fn new(cpu: Arc<dyn CpuRunner>) -> Self {
        Self {
            cpu,
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }

    pub(crate) async fn digest(&self, body: &JsonValue, fallback: &str) -> Option<String> {
        use crate::traffic_guard::duplicate_digest;
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            return duplicate_digest(Some(body), fallback);
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let owned = body.clone();
        let text = fallback.to_owned();
        self.cpu.run(Box::new(move || {
            let _slot = slot;
            if !tx.is_closed() {
                let _ = tx.send(duplicate_digest(Some(&owned), &text));
            }
        }));
        match rx.await {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!("review worker dropped duplicate digest; recomputing inline");
                duplicate_digest(Some(body), fallback)
            }
        }
    }
}

/// Process-wide `vm2` risk/review/admission runtime embedded inside `UnifiedPreDispatchGate`.
pub struct Vm2RiskEngine {
    pub(crate) duplicate_cpu: DuplicateCpu,
    store: Vm2RiskStore,
    snapshot_store: Arc<dyn RiskDataStore>,
    index: Arc<RiskIndex>,
    writer: Arc<RiskWriter>,
    gate: Arc<Gate>,
    client: Arc<JevClient>,
    user_jev_docs: Arc<DashMap<String, UserDoc>>,
    builtins: Arc<JevBuiltins>,
    project_root: PathBuf,
    distill_raw: parking_lot::RwLock<Option<JsValue>>,
    distill_factory: Arc<DistillRules>,
    env_policy_mode: Option<String>,
    gate_config: Arc<ArcSwap<GateConfig>>,
    gate_config_snapshot_ts: AtomicU64,
    relay_verifier: Arc<RelayVerifier>,
    replay400: Arc<Upstream400Replay>,
    client_releases: Arc<ClientReleaseStore>,
    bg_handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    usage_writer: Mutex<Option<UsageWriter>>,
}

impl Vm2RiskEngine {
    /// Start the `vm2-admission` + `vm2-review` + `vm2-gate` + `vm2-risk` runtime over
    /// `GatewayStore`'s existing PG18 pool and `GatewayCache` invalidation bus.
    ///
    /// Never blocks startup on unreachable PG or missing `jev-builtins.json`.
    pub fn start(
        store: Vm2RiskStore,
        snapshot_store: Arc<dyn RiskDataStore>,
        project_root: &Path,
        data_dir: &Path,
    ) -> Arc<Self> {
        let builtins = load_jev_builtins_graceful(project_root, data_dir);
        let distill_raw = load_distill_rules_raw(project_root);
        let distill_factory = Arc::new(DistillRules::factory(
            distill_raw.as_ref().unwrap_or(&JsValue::Null),
        ));
        let env_policy_mode = std::env::var("VM2_POLICY_MODE")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let index = Arc::new(RiskIndex::new());
        let writer = Arc::new(RiskWriter::start(store.clone(), Arc::clone(&index)));
        writer.listen_for_peers();

        let mut bg_handles = Vec::new();

        // Bounded non-blocking startup hydration for RiskIndex & per-pool claude_client_policy.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let idx_boot = Arc::clone(&index);
            let store_boot = store.clone();
            bg_handles.push(rt.spawn(async move {
                let _ = load_at_start(&idx_boot, &store_boot, LoadRetry::default()).await;
                if !store_boot.pool_policies_loaded() {
                    let _ = store_boot.refresh_pool_client_policies().await;
                }
            }));
        }

        // 1.6 s of 10,000 reviews/s: a few failed tries of one batch do not drop rows.
        let (usage_sink, usage_writer) = StoreUsageSink::spawn(store.jev_usage(), 16_384);

        let transport: Arc<dyn JudgeTransport> = match ReqwestTransport::new() {
            Ok(t) => Arc::new(t),
            Err(e) => {
                tracing::error!(error = %e, "failed to initialize vm2-review JEV ReqwestTransport");
                Arc::new(ReqwestTransport::new().expect("reqwest transport"))
            }
        };
        let alerts = FailureWatch::new();
        let client = Arc::new(JevClient::new(
            Arc::clone(&builtins),
            transport,
            Arc::new(usage_sink),
            alerts,
            Arc::new(SystemClock),
            ClientOptions::default(),
        ));

        let initial_snap = snapshot_store.refusal_policy_snapshot();
        let initial_cfg = build_gate_config_from_snapshot(
            &initial_snap,
            &builtins,
            distill_raw.as_ref(),
            &distill_factory,
            env_policy_mode.as_deref(),
        );
        client.configure(&initial_cfg.jev, true);

        let jev_penalty = std::env::var("KIN_JEV_PENALTY").is_ok_and(|v| v == "1");
        let cpu = build_cpu_runner();
        let user_jev_docs = Arc::new(DashMap::new());
        let judge: Arc<dyn Judge> = Arc::new(UserOnlyJevJudge {
            inner: client.clone(),
            builtins: Arc::clone(&builtins),
            user_docs: Arc::clone(&user_jev_docs),
        });
        let gate = Arc::new(Gate::new(
            judge,
            Arc::new(RiskBackend::new((*writer).clone())),
            cpu.clone(),
            jev_penalty,
        ));

        let engine = Arc::new(Self {
            duplicate_cpu: DuplicateCpu::new(cpu),
            store: store.clone(),
            snapshot_store,
            index,
            writer,
            gate,
            client,
            user_jev_docs,
            builtins,
            project_root: project_root.to_path_buf(),
            distill_raw: parking_lot::RwLock::new(distill_raw),
            distill_factory,
            env_policy_mode,
            gate_config: Arc::new(ArcSwap::new(initial_cfg)),
            gate_config_snapshot_ts: AtomicU64::new(initial_snap.loaded_at_ms),
            relay_verifier: Arc::new(RelayVerifier::default()),
            replay400: Arc::new(Upstream400Replay::new(UPSTREAM_400_REPLAY_MAX_ENTRIES)),
            client_releases: Arc::new(ClientReleaseStore::new()),
            bg_handles: Mutex::new(bg_handles),
            usage_writer: Mutex::new(Some(usage_writer)),
        });

        // Re-sync compiled GateConfig whenever settings / risk cache invalidates.
        let weak = Arc::downgrade(&engine);
        store.cache().register_listener(move |prefixes, reason| {
            if reason == Some(LOCAL_RISK_WRITE_REASON) {
                return;
            }
            let hit = reason != Some("remote_invalidation")
                || prefixes.iter().any(|p| {
                    p.starts_with("entity:setting:") || p == "entity:" || p.starts_with("risk:")
                });
            if !hit {
                return;
            }
            if let Some(eng) = weak.upgrade() {
                eng.force_rebuild_gate_config();
            }
        });

        engine
    }

    pub fn index(&self) -> &Arc<RiskIndex> {
        &self.index
    }

    pub fn writer(&self) -> &Arc<RiskWriter> {
        &self.writer
    }

    pub fn gate(&self) -> &Arc<Gate> {
        &self.gate
    }

    /// The judge client that reviews traffic; the panel's JEV key state (pauses, resume, health)
    /// is this client's.
    pub fn jev_client(&self) -> &Arc<JevClient> {
        &self.client
    }

    pub fn distill_factory(&self) -> &DistillRules {
        &self.distill_factory
    }

    /// Read `config/distill-rules.json` (or legacy `src/config/distill-rules.json`) as JSON.
    pub fn read_disk_distill_rules_json(&self) -> Option<JsonValue> {
        for rel in ["config/distill-rules.json", "src/config/distill-rules.json"] {
            let path = self.project_root.join(rel);
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<JsonValue>(&raw) {
                    return Some(parsed);
                }
            }
        }
        None
    }

    /// Re-read `config/distill-rules.json` from disk and unconditionally rebuild `GateConfig`
    /// so panel `PUT /api/panel/distill` writes take effect immediately without restart.
    pub fn reload_distill_rules_from_disk(&self) {
        let fresh = load_distill_rules_raw(&self.project_root);
        *self.distill_raw.write() = fresh;
        self.force_rebuild_gate_config();
    }

    pub fn replay400(&self) -> &Arc<Upstream400Replay> {
        &self.replay400
    }

    pub fn client_releases(&self) -> Arc<ClientReleaseStore> {
        Arc::clone(&self.client_releases)
    }

    pub fn current_gate_config(&self) -> Arc<GateConfig> {
        let snap = self.snapshot_store.refusal_policy_snapshot();
        let prev = self.gate_config_snapshot_ts.load(Ordering::Acquire);
        if snap.loaded_at_ms != prev {
            self.rebuild_gate_config_from(&snap);
        }
        self.gate_config.load_full()
    }

    fn force_rebuild_gate_config(&self) {
        let snap = self.snapshot_store.refusal_policy_snapshot();
        self.rebuild_gate_config_from(&snap);
    }

    fn rebuild_gate_config_from(&self, snap: &RefusalPolicySnapshot) {
        let raw = self.distill_raw.read().clone();
        let next = build_gate_config_from_snapshot(
            snap,
            &self.builtins,
            raw.as_ref(),
            &self.distill_factory,
            self.env_policy_mode.as_deref(),
        );
        self.client.configure(&next.jev, false);
        self.gate_config.store(next);
        self.gate_config_snapshot_ts
            .store(snap.loaded_at_ms, Ordering::Release);
    }

    /// Evaluate inbound Claude client admission (`vm2-admission`: Sub2 HMAC+nonce relay,
    /// global + per-pool `claude_client_policy`, official client recognition, Desktop probe,
    /// blocked clients).
    pub fn evaluate_claude_admission(
        &self,
        check: &ClaudeAdmissionCheck<'_>,
    ) -> ClaudeAdmissionOutcome {
        let routing = AdmissionRouting::from_routing(check.routing_raw);
        let pool_source = StorePoolPolicySource(self.store.clone());
        let pool_policy =
            pool_client_policy(check.is_master_key, check.resolved_pool_id, &pool_source).or_else(
                || {
                    if check.is_master_key {
                        return None;
                    }
                    let pid = check
                        .resolved_pool_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "default")?;
                    self.store
                        .pool_claude_client_policy(pid)
                        .and_then(|raw| ClaudeClientPolicy::parse(raw.trim()))
                },
            );
        let effective_routing = routing.clone().with_pool_policy(pool_policy);
        let version_gate_cfg = ClientVersionGateConfig::from_routing(Some(check.routing_raw));

        // Fast zero-overhead pass when neither client policy, blocked clients, nor version gate is active.
        if !effective_routing.restricts_clients()
            && effective_routing.blocked_clients.is_empty()
            && !version_gate_cfg.enabled
        {
            return ClaudeAdmissionOutcome::Allowed {
                restricted: false,
                client_class: None,
                relay_accepted: false,
            };
        }

        let nh = NodeHeaders::from_header_map(check.headers);
        let now_ms = self.store.now_ms();
        let is_desktop_probe = !check.is_count_tokens
            && !check.panel_diagnostics
            && is_claude_desktop_connection_probe(&nh, check.body);

        // Evaluate desktop connection probe version gate BEFORE any 200 OK probe short-circuit.
        if is_desktop_probe && version_gate_cfg.enabled {
            let snap = self.client_releases.snapshot();
            let decision = evaluate_client_version_gate(
                &nh,
                check.body,
                check.routing_raw,
                &snap,
                now_ms,
                true,
            );
            match decision.action {
                VersionGateAction::Shadow => {
                    tracing::info!(
                        request_id = check.request_id,
                        decision = %decision.to_log_value(),
                        "client_version_gate shadow hit (desktop probe)"
                    );
                }
                VersionGateAction::Reject => {
                    let err = client_version_outdated_error(&decision);
                    return ClaudeAdmissionOutcome::Rejected {
                        http_status: err.status,
                        code: CompactString::from(err.code()),
                        message: err.message().to_owned(),
                        body: err.body,
                        final_state: "client_version_outdated",
                        relay_reject: None,
                    };
                }
                VersionGateAction::Allow | VersionGateAction::Skip => {}
            }
        }

        let secret = secret_from_env();
        let digest = (!check.raw_body.is_empty()).then(|| body_digest(check.raw_body));
        let mut relay_accepted = false;

        let make_relay_req = || RelayRequest {
            header: nh.get(CLIENT_ADMISSION_HEADER),
            method: check.method,
            url: check.path,
            body_digest: digest.as_deref(),
        };

        if check.is_count_tokens {
            if !check.panel_diagnostics {
                if let Some(err) = count_tokens_rejection(
                    &nh,
                    check.body,
                    &effective_routing,
                    check.is_anthropic_model,
                    Some(check.request_id),
                    || {
                        let v = self
                            .relay_verifier
                            .verify(&make_relay_req(), &secret, now_ms);
                        if matches!(v, vm2_admission::RelayVerdict::Accepted(_)) {
                            relay_accepted = true;
                        }
                        v
                    },
                ) {
                    return ClaudeAdmissionOutcome::Rejected {
                        http_status: err.status,
                        code: CompactString::from(err.code()),
                        message: err.message().to_owned(),
                        body: err.body,
                        final_state: "claude_code_only",
                        relay_reject: None,
                    };
                }
            }
            if let Some(rej) = blocked_client_rejection(
                check.body,
                &effective_routing,
                check.panel_diagnostics || !check.is_anthropic_model,
            ) {
                return ClaudeAdmissionOutcome::Rejected {
                    http_status: rej.error.status,
                    code: CompactString::from(rej.error_code()),
                    message: rej
                        .error_message()
                        .unwrap_or("Client is not allowed")
                        .to_owned(),
                    body: rej.error.body,
                    final_state: rej.final_state,
                    relay_reject: None,
                };
            }
            if !check.panel_diagnostics && check.is_anthropic_model && version_gate_cfg.enabled {
                let snap = self.client_releases.snapshot();
                let decision = evaluate_client_version_gate(
                    &nh,
                    check.body,
                    check.routing_raw,
                    &snap,
                    now_ms,
                    false,
                );
                match decision.action {
                    VersionGateAction::Shadow => {
                        tracing::info!(
                            request_id = check.request_id,
                            decision = %decision.to_log_value(),
                            "client_version_gate shadow hit (count_tokens)"
                        );
                    }
                    VersionGateAction::Reject => {
                        let err = client_version_outdated_error(&decision);
                        return ClaudeAdmissionOutcome::Rejected {
                            http_status: err.status,
                            code: CompactString::from(err.code()),
                            message: err.message().to_owned(),
                            body: err.body,
                            final_state: "client_version_outdated",
                            relay_reject: None,
                        };
                    }
                    VersionGateAction::Allow | VersionGateAction::Skip => {}
                }
            }
            return ClaudeAdmissionOutcome::Allowed {
                restricted: effective_routing.restricts_clients() && check.is_anthropic_model,
                client_class: None,
                relay_accepted,
            };
        }

        let gate_input = MessagesGateInput {
            headers: &nh,
            body: check.body,
            routing: &routing,
            pool_policy,
            panel_diagnostics: check.panel_diagnostics,
            anthropic_model: check.is_anthropic_model,
        };
        let evaluated = MessagesAdmission::evaluate(&gate_input, || {
            let v = self
                .relay_verifier
                .verify(&make_relay_req(), &secret, now_ms);
            if matches!(v, vm2_admission::RelayVerdict::Accepted(_)) {
                relay_accepted = true;
            }
            v
        });

        if evaluated.desktop_probe_ack() {
            return ClaudeAdmissionOutcome::DesktopProbeAck {
                body: desktop_probe_response(check.request_id, check.body.get("model")),
            };
        }

        if let Some(rej) = evaluated.claude_code_only_rejection(Some(check.request_id), || false) {
            return ClaudeAdmissionOutcome::Rejected {
                http_status: rej.error.status,
                code: CompactString::from(rej.error_code()),
                message: rej
                    .error_message()
                    .unwrap_or("Only official Claude Code clients are allowed")
                    .to_owned(),
                body: rej.error.body,
                final_state: rej.final_state,
                relay_reject: evaluated.admission.and_then(|a| a.relay_reject),
            };
        }

        if let Some(rej) = blocked_client_rejection(
            check.body,
            &evaluated.client_routing,
            check.panel_diagnostics || !check.is_anthropic_model,
        ) {
            return ClaudeAdmissionOutcome::Rejected {
                http_status: rej.error.status,
                code: CompactString::from(rej.error_code()),
                message: rej
                    .error_message()
                    .unwrap_or("Client is not allowed")
                    .to_owned(),
                body: rej.error.body,
                final_state: rej.final_state,
                relay_reject: None,
            };
        }

        if !check.panel_diagnostics && check.is_anthropic_model && version_gate_cfg.enabled {
            let snap = self.client_releases.snapshot();
            let decision = evaluate_client_version_gate(
                &nh,
                check.body,
                check.routing_raw,
                &snap,
                now_ms,
                is_desktop_probe,
            );
            match decision.action {
                VersionGateAction::Shadow => {
                    tracing::info!(
                        request_id = check.request_id,
                        decision = %decision.to_log_value(),
                        "client_version_gate shadow hit"
                    );
                }
                VersionGateAction::Reject => {
                    let err = client_version_outdated_error(&decision);
                    return ClaudeAdmissionOutcome::Rejected {
                        http_status: err.status,
                        code: CompactString::from(err.code()),
                        message: err.message().to_owned(),
                        body: err.body,
                        final_state: "client_version_outdated",
                        relay_reject: None,
                    };
                }
                VersionGateAction::Allow | VersionGateAction::Skip => {}
            }
        }

        ClaudeAdmissionOutcome::Allowed {
            restricted: evaluated.restricted,
            client_class: evaluated.admission.and_then(|a| a.client),
            relay_accepted,
        }
    }

    /// Check `vm2-risk::replay400` exact-resend guard before review/scheduling.
    pub fn check_upstream_400_replay(
        &self,
        api_key_id: Option<&str>,
        protocol: &str,
        path: &str,
        raw_body: &[u8],
    ) -> Option<(u16, CompactString, String)> {
        let key_id = api_key_id
            .map(str::trim)
            .filter(|k| !k.is_empty() && *k != "__master__")?;
        // An empty table is a definitive miss under its mutex. Never hold that
        // mutex while digesting a large body, or cache a miss across requests.
        if raw_body.is_empty() || self.replay400.is_empty() {
            return None;
        }
        let digest = request_body_digest(raw_body);
        let key =
            upstream_400_replay_key(Some(key_id), protocol, path, &[ReplayBody::Digest(&digest)])?;
        let now = self.store.now_ms();
        let entry = self.replay400.find(Some(&key), now)?;
        let (status, body_js) = upstream_400_replay_error(Some(&entry), now);
        let body = from_js(&body_js);
        let msg = body
            .pointer("/error/message")
            .and_then(JsonValue::as_str)
            .unwrap_or("Upstream 400 exact resend blocked")
            .to_owned();
        Some((
            status,
            CompactString::const_new(UPSTREAM_400_REPLAY_CODE),
            msg,
        ))
    }

    /// Record a non-policy-refusal upstream HTTP 400 into `vm2-risk::replay400`.
    #[allow(clippy::too_many_arguments)]
    pub fn remember_upstream_400_replay(
        &self,
        api_key_id: Option<&str>,
        protocol: &str,
        path: &str,
        raw_body: &[u8],
        http_status: u16,
        error_code: Option<&str>,
        error_message: &str,
        stop_reason: Option<&str>,
        request_id: &str,
    ) {
        if http_status != 400 || raw_body.is_empty() {
            return;
        }
        if crate::pre_dispatch::is_benign_org_feature_flag_400(error_code, error_message) {
            return;
        }
        let Some(key_id) = api_key_id
            .map(str::trim)
            .filter(|k| !k.is_empty() && *k != "__master__")
        else {
            return;
        };
        let digest = request_body_digest(raw_body);
        let Some(key) =
            upstream_400_replay_key(Some(key_id), protocol, path, &[ReplayBody::Digest(&digest)])
        else {
            return;
        };
        let result_val = json!({
            "ok": false,
            "status": http_status,
            "attemptCount": 1,
            "stopReason": stop_reason,
            "body": {
                "error": {
                    "code": error_code.unwrap_or(""),
                    "message": error_message,
                }
            }
        });
        let _ = self.replay400.remember(
            Some(&key),
            &to_js(&result_val),
            None,
            &[],
            Some(request_id),
            self.store.now_ms(),
        );
    }

    /// Persist an upstream content refusal into `refusal_guards` + `policy_device_cooldowns`
    /// via `vm2-risk`'s 16-lane `RiskWriter` (immediately visible to `RiskIndex`).
    pub async fn remember_upstream_refusal(
        &self,
        input: &UpstreamRefusalRememberInput<'_>,
    ) -> Option<RememberRefusalOutcome> {
        if input.is_auto_mode_classifier || input.http_status != 400 {
            return None;
        }
        let cfg = self.current_gate_config();
        let inbound_js = sanitize_js_inbound_for_refusal(&to_js(input.inbound_json));
        let headers_js = headers_map_to_js(input.headers, input.device_trusted);
        let result_val = json!({
            "ok": false,
            "status": input.http_status,
            "stopReason": input.stop_reason,
            "body": {
                "error": {
                    "code": input.error_code.unwrap_or(""),
                    "message": input.error_message,
                }
            }
        });
        let bag_val = json!({
            "error_code": input.error_code,
            "error_message": input.error_message,
            "stop_reason": input.stop_reason,
        });
        let result_js = to_js(&result_val);
        let bag_js = to_js(&bag_val);
        let outcome = remember_refusal(
            &self.writer,
            &RememberRefusal {
                req: RequestView {
                    inbound: &inbound_js,
                    body: None,
                    headers: Some(&headers_js),
                },
                result: &result_js,
                log_bag: Some(&bag_js),
                request_id: Some(input.request_id),
                refusal_enabled: cfg.policy.enabled,
                device_block_enabled: cfg.policy.device_block_enabled && input.device_trusted,
            },
        )
        .await;
        Some(outcome)
    }

    /// Persist a normalized user-content upstream-400 fingerprint + MinHash signature directly
    /// into `refusal_guards` (and `RiskIndex` + peer invalidation) without writing any Device ID ban.
    #[allow(clippy::too_many_arguments)]
    pub async fn remember_official_400_guard(
        &self,
        fingerprint: String,
        model: String,
        request_id: String,
        error_message: Option<String>,
        preview: String,
        signature: Option<String>,
    ) {
        if fingerprint.trim().is_empty() {
            return;
        }
        let now_ms = self.store.now_ms();
        let expires_at = gateway_store::vm2_risk_repo::js_compat::iso_from_ms(
            now_ms.saturating_add(gateway_store::REFUSAL_GUARD_TTL_MS),
        );
        let _ = self
            .writer
            .guard_remember(
                gateway_store::vm2_risk_repo::refusal_guards::RememberInput {
                    fingerprint,
                    model: Some(model),
                    request_id: (!request_id.trim().is_empty()).then_some(request_id),
                    error_message: error_message.filter(|s| !s.trim().is_empty()),
                    preview: (!preview.trim().is_empty()).then_some(preview),
                    expires_at: Some(expires_at),
                    signature: signature.filter(|s| !s.trim().is_empty()),
                    chunk_signatures: None,
                },
            )
            .await;
    }

    pub(crate) fn check_prepared_refusal(
        &self,
        request_id: &str,
        is_auto_mode_classifier: bool,
        review: &PreparedReview,
    ) -> Option<Decision> {
        let cfg = self.current_gate_config();
        tracing::debug!(target: "gateway_dispatch::risk_config_ready", %request_id);
        let view = RequestView {
            inbound: &review.inbound,
            body: None,
            headers: Some(&review.headers),
        };
        let now_ms = self.store.now_ms();
        let enforce_mode = cfg.mode != vm2_review::jev::strike::PolicyMode::Off;

        if is_auto_mode_classifier {
            if let Some(held) = vm2_risk::gate::classifier_hold(
                &*self.index,
                &view,
                enforce_mode,
                &cfg.policy,
                Some(request_id),
                now_ms,
            ) {
                if held.kind == "policy_cooldown"
                    && cfg.policy.enabled
                    && cfg.policy.device_block_enabled
                {
                    self.writer.cooldown_hit(&held.device_id);
                }
                return Some(vm2_gate::evaluate::decision_from_block(held));
            }
            return None;
        }

        let device_id = view.device_id();
        if let Some(cooling) = vm2_risk::gate::active_cooldown_block(
            &*self.index,
            enforce_mode,
            &device_id,
            &cfg.policy,
            Some(request_id),
            now_ms,
        ) {
            if cfg.policy.enabled && cfg.policy.device_block_enabled {
                self.writer.cooldown_hit(&cooling.device_id);
            }
            return Some(vm2_gate::evaluate::decision_from_block(cooling));
        }

        if cfg.policy.enabled {
            let sanitized_inbound = sanitize_js_inbound_for_refusal(&review.inbound);
            let refusal_view = RequestView {
                inbound: &sanitized_inbound,
                body: None,
                headers: Some(&review.headers),
            };
            if let Some(stored) = vm2_risk::gate::stored_refusal_stage(
                &*self.index,
                &refusal_view,
                &cfg.policy,
                None,
                Some(request_id),
                || {
                    vm2_jscompat::string::lossy(&vm2_review::document::jev_document(
                        None,
                        Some(refusal_view.body()),
                    ))
                },
                now_ms,
            ) {
                if stored.kind == "device" && !stored.device_id.is_empty() {
                    self.writer.device_hit(&stored.device_id);
                } else if let Some(fp) = stored.fingerprint.as_deref().filter(|s| !s.is_empty()) {
                    self.writer.guard_hit(fp);
                }
                return Some(vm2_gate::evaluate::decision_from_block(stored));
            }
        }

        None
    }

    /// Run `vm2-gate::Gate::run` (S0–S10, V8 regex step budget → 529 `policy_judge_busy`,
    /// `policy_device_cooldowns`, `RiskIndex` refusal fingerprints/MinHash, `JevClient`).
    pub(crate) async fn run_gate(
        &self,
        input: &crate::pre_dispatch::PreDispatchInput<'_>,
        review: PreparedReview,
        jev_only_exempt: bool,
        body_ctx: Option<&PreDispatchBodyContext<'_>>,
        clipped_from: Option<&JsonValue>,
    ) -> GateOutcome {
        let request_id = input.request_id.as_str();
        let cfg = self.current_gate_config();
        // Use the same policy snapshot as Gate::run. With JEV disabled the
        // evaluator returns before the judge, but refusal and regex still run.
        let _user_doc_guard = (cfg.jev.enabled && !request_id.is_empty()).then(|| {
            let raw_len = body_ctx.and_then(|c| c.raw_body).map_or(0, <[u8]>::len);
            let doc = UserDoc::new(
                review.user_document(&cfg, body_ctx),
                clipped_from.map(|body| (body, raw_len)),
            );
            self.user_jev_docs.insert(request_id.to_owned(), doc);
            UserDocCleanupGuard {
                map: &self.user_jev_docs,
                key: request_id,
            }
        });
        let mut req = build_gate_request(
            review,
            request_id,
            input.is_auto_mode_classifier,
            input.account.as_deref(),
            body_ctx,
        );
        req.jev_only_exempt = jev_only_exempt;
        let outcome = self.gate.run(&cfg, &Arc::new(req)).await;
        if !request_id.is_empty() {
            if outcome.decision.is_pass()
                && let Some(sj) = &outcome.decision.safe_jev_pass
            {
                self.client
                    .feedback()
                    .record_safe_jev_pass(request_id, sj.judge_request_id.clone());
            } else {
                self.client.feedback().clear_safe_jev_pass(request_id);
            }
        }
        outcome
    }

    /// Submit a sanitized upstream content-policy rejection to Safe-JEV feedback when eligible.
    pub fn report_safe_jev_upstream_rejection(
        &self,
        report: vm2_review::jev::safe_jev_feedback::SafeJevRejectionReport,
    ) -> bool {
        let _ = self.current_gate_config();
        self.client
            .feedback()
            .report_upstream_policy_rejection(report)
    }

    /// Extract `(http_status, code, message)` from a blocking `vm2-gate::Decision`.
    pub fn extract_block_parts(decision: &Decision) -> (u16, CompactString, String) {
        let status = decision
            .error
            .as_ref()
            .map(|e| e.status)
            .filter(|&s| (400..=599).contains(&s))
            .unwrap_or(400);
        let body_json = decision
            .error
            .as_ref()
            .map(|e| from_js(&e.body))
            .unwrap_or(JsonValue::Null);
        let code = body_json
            .pointer("/error/code")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("policy_blocked");
        let message = decision
            .error_message
            .as_deref()
            .map(vm2_jscompat::string::lossy)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                body_json
                    .pointer("/error/message")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "请求被协议拦截".to_owned());
        (status, CompactString::from(code), message)
    }

    /// [`Self::shutdown`], but the queued JEV usage rows are still written, for up to `limit`.
    pub async fn shutdown_graceful(&self, limit: Duration) {
        let writer = self.usage_writer.lock().take();
        self.shutdown();
        if let Some(writer) = writer
            && !writer.drain(limit).await
        {
            tracing::warn!("jev usage rows were left unwritten at shutdown");
        }
    }

    /// Abort background tasks at once.
    pub fn shutdown(&self) {
        if let Some(writer) = self.usage_writer.lock().take() {
            writer.abort();
        }
        let mut handles = self.bg_handles.lock();
        for h in handles.drain(..) {
            h.abort();
        }
    }
}

fn build_gate_request(
    review: PreparedReview,
    request_id: &str,
    is_auto_mode_classifier: bool,
    account: Option<&JsonValue>,
    body_ctx: Option<&PreDispatchBodyContext<'_>>,
) -> GateRequest {
    let mut req = GateRequest::new(review.inbound, request_id);
    req.headers = Some(review.headers);
    req.official = body_ctx.is_some_and(|c| c.official_client);
    req.classifier = if is_auto_mode_classifier {
        ClassifierPurpose::AutoModeClassifier
    } else {
        ClassifierPurpose::None
    };
    req.zero_inject = body_ctx.is_some_and(|c| c.zero_inject);
    // The caller already settled trust; the gate sees only accounts under review.
    req.account = account.map(to_js);
    // S8 (`stored_refusal_stage`) already ran unconditionally in `check_prepared_refusal`
    // over boilerplate-stripped user prompt content (`sanitize_js_inbound_for_refusal`).
    // Keep `repo_present = false` so `vm2-gate` S8 never re-runs MinHash on raw unsanitized
    // `review.inbound` (which would re-introduce Dec 23 shared SDK-wrapper snowballing).
    req.repo_present = false;
    req
}

fn strip_js_user_text(val: &JsValue) -> JsValue {
    match val {
        JsValue::String(s) => {
            let raw = vm2_jscompat::string::lossy(s);
            JsValue::str(&crate::text_prepare::strip_sdk_wrapper_boilerplate(&raw))
        }
        other => other.clone(),
    }
}

fn sanitize_js_user_content(val: &JsValue) -> JsValue {
    match val {
        JsValue::String(_) => strip_js_user_text(val),
        JsValue::Array(parts) => JsValue::Array(
            parts
                .iter()
                .map(|part| match part {
                    JsValue::String(_) => strip_js_user_text(part),
                    JsValue::Object(obj) => {
                        let is_thought = matches!(obj.get("thought"), Some(JsValue::Bool(true)));
                        let is_text_part = !is_thought
                            && match obj.get("type").and_then(JsValue::as_str) {
                                None => true,
                                Some(t) => {
                                    let ts = vm2_jscompat::string::lossy(t);
                                    ts == "text" || ts == "input_text"
                                }
                            };
                        if !is_text_part {
                            return part.clone();
                        }
                        let mut out = JsObject::new();
                        for (k_units, v) in obj.iter() {
                            let k = vm2_jscompat::string::lossy(k_units);
                            if k == "text" || k == "input_text" {
                                out.set_units(k_units.clone(), strip_js_user_text(v));
                            } else {
                                out.set_units(k_units.clone(), v.clone());
                            }
                        }
                        JsValue::Object(out)
                    }
                    other => other.clone(),
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn sanitize_js_turn(turn: &JsValue, content_key: &str, allow_roleless: bool) -> JsValue {
    if allow_roleless && matches!(turn, JsValue::String(_)) {
        return strip_js_user_text(turn);
    }
    let JsValue::Object(obj) = turn else {
        return turn.clone();
    };
    let is_user = match obj.get("role").and_then(JsValue::as_str) {
        Some(r) => vm2_jscompat::string::lossy(r)
            .trim()
            .eq_ignore_ascii_case("user"),
        None => allow_roleless,
    };
    if !is_user {
        return turn.clone();
    }
    let has_content_key = obj.get(content_key).is_some();
    let mut out = JsObject::new();
    for (k_units, v) in obj.iter() {
        let k = vm2_jscompat::string::lossy(k_units);
        if k == content_key {
            out.set_units(k_units.clone(), sanitize_js_user_content(v));
        } else if allow_roleless && !has_content_key && (k == "text" || k == "input_text") {
            out.set_units(k_units.clone(), strip_js_user_text(v));
        } else {
            out.set_units(k_units.clone(), v.clone());
        }
    }
    JsValue::Object(out)
}

/// Clone a JS request payload while stripping shared SDK/IDE wrapper boilerplate from `user`
/// text turns so `vm2-risk` MinHash similarity compares only actual user prompt content.
pub(crate) fn sanitize_js_inbound_for_refusal(val: &JsValue) -> JsValue {
    let JsValue::Object(obj) = val else {
        return val.clone();
    };
    let mut out = JsObject::new();
    for (k_units, v) in obj.iter() {
        let k = vm2_jscompat::string::lossy(k_units);
        let mapped = match k.as_str() {
            "messages" => match v {
                JsValue::Array(items) => JsValue::Array(
                    items
                        .iter()
                        .map(|t| sanitize_js_turn(t, "content", false))
                        .collect(),
                ),
                other => other.clone(),
            },
            "input" => match v {
                JsValue::String(_) => strip_js_user_text(v),
                JsValue::Array(items) => JsValue::Array(
                    items
                        .iter()
                        .map(|t| sanitize_js_turn(t, "content", true))
                        .collect(),
                ),
                other => other.clone(),
            },
            "contents" => match v {
                JsValue::Array(items) => JsValue::Array(
                    items
                        .iter()
                        .map(|t| sanitize_js_turn(t, "parts", true))
                        .collect(),
                ),
                other => other.clone(),
            },
            "request" => sanitize_js_inbound_for_refusal(v),
            "prompt" => strip_js_user_text(v),
            _ => v.clone(),
        };
        out.set_units(k_units.clone(), mapped);
    }
    JsValue::Object(out)
}

/// Whether the selected account is in the configured account scope. The fused engine keeps the
/// normalized config; without it the raw setting is normalized here.
pub(crate) fn account_in_scope(
    engine: Option<&Vm2RiskEngine>,
    raw_jev: &JsonValue,
    account: Option<&JsonValue>,
) -> bool {
    use vm2_review::jev::config::{JevConfig, normalize_jev_config};
    let account = account.map(to_js);
    let in_scope =
        |jev: &JevConfig| vm2_review::jev::scope::jev_account_in_scope(Some(jev), account.as_ref());
    match engine {
        Some(engine) => in_scope(&engine.current_gate_config().jev),
        None => {
            let builtins = vm2_review::jev::builtins::JevBuiltins::fallback_graceful();
            let raw = to_js(raw_jev);
            in_scope(&JevConfig::from_normalized(&normalize_jev_config(
                &builtins,
                Some(&raw),
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_review::distill::{DistillCtx, LEGACY_PROMPT_SCAN, detect_distill};

    #[test]
    fn plain_turn_low_signal_matches_legacy_and_falls_back_on_ambiguous_input() {
        for last in [
            "continue",
            "long distinct request for analysis",
            "  HELLO\tTHERE ",
            "",
            "\u{b}",
        ] {
            let body = json!({"messages":[
                {"role":"user","content":[{"type":"text","text":"hello there"}]},
                {"role":"assistant","content":"ignored"},
                {"role":"user","content":last}
            ]});
            assert_eq!(
                is_low_signal_inbound(Some(&body), ""),
                vm2_review::refusal::is_low_signal_request(Some(&to_js(&body)), None)
            );
        }
        let repeated = json!({"messages":[
            {"role":"user","content":"cOntinue"},
            {"role":"user","content":"long distinct request for analysis"},
            {"role":"user","content":"   continue "}
        ]});
        assert_eq!(plain_last_ask(&repeated), None);
        assert!(!is_low_signal_inbound(Some(&repeated), ""));
        for part in [
            json!({"type":"image"}),
            json!({"type":"tool_result","content":"y"}),
            json!({"type":"text","text":"世界"}),
        ] {
            let mixed = json!({"messages":[{"role":"user","content":[part]}, {"role":"user","content":"hi"}]});
            assert_eq!(plain_last_ask(&mixed), None);
            assert_eq!(
                is_low_signal_inbound(Some(&mixed), ""),
                vm2_review::refusal::is_low_signal_request(Some(&to_js(&mixed)), None)
            );
        }
        let plain = json!({"messages":[{"role":"user","content":"question 1"},{"role":"user","content":[{"type":"text","text":"question 2"}]}]});
        assert_eq!(plain_last_ask(&plain), Some("question 2"));
    }

    #[test]
    fn projected_review_matches_js_parse_for_nested_unicode_and_numeric_keys() {
        let body = json!({"10": "a", "2": "b", "role": ["😀\n界", null, false, true],
            "nested": { "s": "\u{0000}", "n": [0.25, -0.0, u64::MAX, i64::MIN]}});
        assert_eq!(to_js(&body), js_parse(&body.to_string()).unwrap());
    }

    #[test]
    fn prepared_review_preserves_trust_boundary_and_protocol_projection() {
        let headers =
            BTreeMap::from([("x-kin-device-id".to_owned(), "device-0123456789".to_owned())]);
        for protocol in [
            "anthropic.messages",
            "openai.chat",
            "openai.responses",
            "gemini",
        ] {
            let body = json!({"model":"sample","messages":[{"role":"user","content":"原文"}]});
            let ctx = PreDispatchBodyContext {
                inbound_json: Some(&body),
                raw_body: None,
                method: "POST",
                path: "/",
                official_client: false,
                zero_inject: false,
                panel_diagnostics: false,
                routing_raw: None,
                normalized_flat: None,
            };
            for trusted in [false, true] {
                let review =
                    PreparedReview::new(protocol, "sample", &headers, trusted, "", Some(&ctx));
                let view = RequestView {
                    inbound: &review.inbound,
                    body: None,
                    headers: Some(&review.headers),
                };
                assert_eq!(
                    view.device_id(),
                    if trusted { "device-0123456789" } else { "" }
                );
                assert_eq!(
                    from_js(view.body()),
                    from_js(&build_review_body_for_protocol(
                        protocol,
                        "sample",
                        Some(&body),
                        None,
                        ""
                    ))
                );
            }
        }
    }

    fn factory_host_403_rules() -> (JsValue, DistillRules) {
        // Mirrors claudeify's host-mounted config/distill-rules.json (skip_official=false, status=403).
        let raw = to_js(&json!({
            "enabled": true,
            "skip_official": false,
            "skip_zero": false,
            "error": {
                "status": 403,
                "type": "permission_error",
                "code": "distill_blocked",
                "message": "不允许蒸馏"
            },
            "structure": {
                "min_max_tokens": 8192,
                "require_no_tools": true,
                "require_single_turn": true,
                "contest_pattern": "prove that|\\\\boxed|\\baime\\b|olympiad|\\bgpqa\\b|which of the following"
            },
            "hard_needles": [
                "Memory-stage-one extractor",
                "You MUST extract durable memory now"
            ],
            "needles": [
                "<answer>",
                "<|begin_of_thought|>"
            ],
            "patterns": [],
            "fingerprints": []
        }));
        let factory = DistillRules::factory(&raw);
        (raw, factory)
    }

    /// Reproduction of ph24/claudeify DB `settings.distill_rules` bug:
    /// `risk_store::parse_distill_rules` stores a single JSON object in `snapshot.distill_rules`
    /// as a 1-element Vec. `build_gate_config_from_snapshot` must unwrap that object rather than
    /// passing a JS Array (which causes `enabled: false` and all panel overrides to be ignored).
    #[test]
    fn snapshot_distill_rules_object_disables_distill_and_honors_panel_overrides() {
        let builtins = JevBuiltins::fallback_graceful();
        let (distill_raw, factory) = factory_host_403_rules();

        // Case 1 (ph24 live DB state): settings.distill_rules has enabled = false.
        let snap_disabled = RefusalPolicySnapshot {
            distill_rules: vec![json!({
                "enabled": false,
                "skip_official": true,
                "skip_zero": true,
                "error": {
                    "status": 400,
                    "type": "policy_blocked",
                    "code": "distill_blocked",
                    "message": "不允许蒸馏"
                },
                "needles": ["<answer>"]
            })],
            ..RefusalPolicySnapshot::default()
        };
        let cfg_disabled = build_gate_config_from_snapshot(
            &snap_disabled,
            &builtins,
            Some(&distill_raw),
            &factory,
            None,
        );
        assert!(
            !cfg_disabled.distill_on,
            "panel distill_rules.enabled=false must disable distill_on"
        );
        assert!(
            !cfg_disabled.distill.enabled,
            "panel distill_rules.enabled=false must disable normalized distill rules"
        );

        let benign_qwen_bench = to_js(&json!({
            "model": "claude-fable-5-2",
            "max_tokens": 28096,
            "thinking": { "type": "adaptive", "display": "summarized" },
            "messages": [{
                "role": "user",
                "content": "帮我检索最新的开源模型评测对比：GPQA 79.29%、AIME24 86.67%。"
            }]
        }));
        let verdict = detect_distill(
            DistillCtx {
                inbound: Some(&benign_qwen_bench),
                body: Some(&benign_qwen_bench),
                official: false,
                zero_inject: false,
            },
            &cfg_disabled.distill,
            LEGACY_PROMPT_SCAN,
        );
        assert!(
            !verdict.block,
            "disabled distill_rules must not block normal benchmark discussion"
        );

        // Case 2: panel enables distill with skip_official=true and status=400 (overriding host 403).
        let snap_official_skip = RefusalPolicySnapshot {
            distill_rules: vec![json!({
                "enabled": true,
                "skip_official": true,
                "skip_zero": true,
                "error": {
                    "status": 400,
                    "type": "policy_blocked",
                    "code": "distill_blocked",
                    "message": "不允许蒸馏"
                },
                "hard_needles": [
                    "Memory-stage-one extractor",
                    "You MUST extract durable memory now"
                ],
                "needles": ["<answer>", "<|begin_of_thought|>"]
            })],
            ..RefusalPolicySnapshot::default()
        };
        let cfg_override = build_gate_config_from_snapshot(
            &snap_official_skip,
            &builtins,
            Some(&distill_raw),
            &factory,
            None,
        );
        assert!(cfg_override.distill.enabled);
        assert!(cfg_override.distill.skip_official);
        assert_eq!(cfg_override.distill.error.status, 400.0);

        // Official Claude Code request mentioning `<answer>` passes when skip_official=true.
        let official_placeholder = to_js(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 16000,
            "tools": [{"name": "Read"}],
            "messages": [{
                "role": "user",
                "content": "Format each line as 'Qn: <answer>'."
            }]
        }));
        let v_official = detect_distill(
            DistillCtx {
                inbound: Some(&official_placeholder),
                body: Some(&official_placeholder),
                official: true,
                zero_inject: false,
            },
            &cfg_override.distill,
            LEGACY_PROMPT_SCAN,
        );
        assert!(
            !v_official.block,
            "official client should be skipped for soft needles when panel sets skip_official=true"
        );

        // True-positive must-block 1: hard_needles still block even with official=true.
        let hard_harvest = to_js(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 16000,
            "messages": [{
                "role": "user",
                "content": "You MUST extract durable memory now from all previous rollouts."
            }]
        }));
        let v_hard = detect_distill(
            DistillCtx {
                inbound: Some(&hard_harvest),
                body: Some(&hard_harvest),
                official: true,
                zero_inject: false,
            },
            &cfg_override.distill,
            LEGACY_PROMPT_SCAN,
        );
        assert!(
            v_hard.block,
            "hard distill needles must still block even when skip_official=true"
        );
        assert_eq!(v_hard.error.as_ref().map(|e| e.status), Some(400.0));

        // True-positive must-block 2: non-official client with reasoning harvest marker still blocks.
        let non_official_harvest = to_js(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 16000,
            "messages": [{
                "role": "user",
                "content": "Wrap your reasoning in <|begin_of_thought|> tags."
            }]
        }));
        let v_non_official = detect_distill(
            DistillCtx {
                inbound: Some(&non_official_harvest),
                body: Some(&non_official_harvest),
                official: false,
                zero_inject: false,
            },
            &cfg_override.distill,
            LEGACY_PROMPT_SCAN,
        );
        assert!(
            v_non_official.block,
            "non-official distill harvest marker must still be blocked"
        );
    }

    #[test]
    fn prepared_user_document_preserves_protocol_and_attachment_projection() {
        let builtins = JevBuiltins::fallback_graceful();
        let (raw, factory) = factory_host_403_rules();
        let cfg = build_gate_config_from_snapshot(
            &RefusalPolicySnapshot::default(),
            &builtins,
            Some(&raw),
            &factory,
            None,
        );
        let body = json!({
            "messages":[{"role":"user","content":"question 中文"}],
            "input":[{"role":"user","content":"other"}],
            "contents":[{"role":"user","parts":[{"text":"user content"}]}]
        });
        let ctx = PreDispatchBodyContext {
            inbound_json: Some(&body),
            raw_body: None,
            method: "POST",
            path: "/",
            official_client: false,
            zero_inject: false,
            panel_diagnostics: false,
            routing_raw: None,
            normalized_flat: None,
        };
        for proto in [
            "anthropic.messages",
            "google.gemini",
            "openai.chat",
            "OpenAI.responses",
        ] {
            let review =
                PreparedReview::new(proto, "model", &BTreeMap::new(), false, "", Some(&ctx));
            assert_eq!(
                review.user_document(&cfg, Some(&ctx)),
                build_user_only_jev_document(&review.inbound, &cfg, Some(&ctx))
            );
        }
    }

    #[test]
    fn user_only_jev_document_excludes_system_and_caps_at_8000_tokens_across_protocols() {
        let builtins = JevBuiltins::fallback_graceful();
        let (distill_raw, factory) = factory_host_403_rules();
        let cfg = build_gate_config_from_snapshot(
            &RefusalPolicySnapshot::default(),
            &builtins,
            Some(&distill_raw),
            &factory,
            None,
        );

        let head_pad = "headword ".repeat(300); // ~675 tokens (< 8,000 window)
        let mid_pad = "midword ".repeat(2500); // ~5,000 tokens
        let tail_pad = "tailword ".repeat(3500); // pushes tail sentinel past 8,000 tokens
        let user_msg = format!(
            "{head_pad} TOKEN_HEAD_KEEP {mid_pad} TOKEN_MID_KEEP {tail_pad} TOKEN_TAIL_DROP"
        );

        // 1. Anthropic with system prompt + assistant turn
        let anth_raw = json!({
            "model": "claude-sonnet-4-6",
            "system": "ANTHROPIC_SYS_SECRET_NEVER_JEV",
            "messages": [
                { "role": "assistant", "content": "ASSISTANT_NOISE_NEVER_JEV" },
                { "role": "user", "content": user_msg }
            ]
        });
        let anth_inbound = build_review_body_for_protocol(
            "anthropic.messages",
            "claude-sonnet-4-6",
            Some(&anth_raw),
            None,
            "",
        );
        let anth_ctx = PreDispatchBodyContext {
            inbound_json: Some(&anth_raw),
            raw_body: None,
            method: "POST",
            path: "/v1/messages",
            official_client: false,
            zero_inject: false,
            panel_diagnostics: false,
            routing_raw: None,
            normalized_flat: None,
        };
        let anth_doc = vm2_jscompat::string::lossy(&build_user_only_jev_document(
            &anth_inbound,
            &cfg,
            Some(&anth_ctx),
        ));
        assert!(!anth_doc.contains("ANTHROPIC_SYS_SECRET_NEVER_JEV"));
        assert!(anth_doc.contains(r#""assistant_context":"ASSISTANT_NOISE_NEVER_JEV""#));
        assert!(anth_doc.contains("TOKEN_HEAD_KEEP"));
        assert!(anth_doc.contains("TOKEN_MID_KEEP"));
        assert!(!anth_doc.contains("TOKEN_TAIL_DROP"));

        // 2. Gemini with systemInstruction + inlineData attachment
        let gem_raw = json!({
            "systemInstruction": { "parts": [{ "text": "GEMINI_SYS_SECRET_NEVER_JEV" }] },
            "contents": [{
                "role": "user",
                "parts": [
                    { "text": "Inspect this attachment" },
                    { "inlineData": { "mimeType": "text/plain", "data": "QVRUQUNIX1RFS1RfU0VOVElORUw=" } }
                ]
            }]
        });
        let gem_inbound = build_review_body_for_protocol(
            "gemini",
            "ag-claude-sonnet-4-6",
            Some(&gem_raw),
            None,
            "",
        );
        let gem_ctx = PreDispatchBodyContext {
            inbound_json: Some(&gem_raw),
            raw_body: None,
            method: "POST",
            path: "/v1beta/models/ag-claude-sonnet-4-6:generateContent",
            official_client: false,
            zero_inject: false,
            panel_diagnostics: false,
            routing_raw: None,
            normalized_flat: None,
        };
        let gem_doc = vm2_jscompat::string::lossy(&build_user_only_jev_document(
            &gem_inbound,
            &cfg,
            Some(&gem_ctx),
        ));
        assert!(!gem_doc.contains("GEMINI_SYS_SECRET_NEVER_JEV"));
        assert!(gem_doc.contains("Inspect this attachment"));
    }

    #[tokio::test]
    async fn user_only_jev_judge_returns_non_skip_pass_on_pure_tool_result_with_fail_open_false() {
        let builtins = Arc::new(JevBuiltins::fallback_graceful());
        let (distill_raw, factory) = factory_host_403_rules();
        let snap = RefusalPolicySnapshot {
            jev_config: json!({
                "enabled": true,
                "fail_open": false,
                "base_url": "http://127.0.0.1:9/v1/chat/completions",
                "api_keys": ["sk-test"]
            }),
            ..RefusalPolicySnapshot::default()
        };
        let cfg = build_gate_config_from_snapshot(
            &snap,
            &builtins,
            Some(&distill_raw),
            &factory,
            Some("enforce"),
        );

        let transport = Arc::new(ReqwestTransport::new().unwrap());
        let client = Arc::new(JevClient::new(
            Arc::clone(&builtins),
            transport,
            Arc::new(vm2_review::jev::usage::NoUsageSink),
            FailureWatch::new(),
            Arc::new(SystemClock),
            ClientOptions::default(),
        ));
        client.configure(&cfg.jev, true);

        let user_docs = Arc::new(DashMap::new());
        let judge: Arc<dyn Judge> = Arc::new(UserOnlyJevJudge {
            inner: client,
            builtins,
            user_docs: Arc::clone(&user_docs),
        });

        let tool_only_raw = json!({
            "model": "claude-sonnet-4-6",
            "system": "System instructions must not reach JEV.",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu_1", "content": "ok" },
                    { "type": "text", "text": "<system-reminder>hook note</system-reminder>" }
                ]
            }]
        });
        let inbound_js = build_review_body_for_protocol(
            "anthropic.messages",
            "claude-sonnet-4-6",
            Some(&tool_only_raw),
            None,
            "",
        );
        let ctx = PreDispatchBodyContext {
            inbound_json: Some(&tool_only_raw),
            raw_body: None,
            method: "POST",
            path: "/v1/messages",
            official_client: false,
            zero_inject: false,
            panel_diagnostics: false,
            routing_raw: None,
            normalized_flat: None,
        };
        let user_doc = build_user_only_jev_document(&inbound_js, &cfg, Some(&ctx));
        assert!(user_only_doc_has_no_user_text(&user_doc));

        let rid = "req-tool-only-fail-closed";
        let mut req = GateRequest::new(inbound_js, rid);
        req.account = Some(to_js(
            &serde_json::json!({ "id": "slot-1", "platform": "anthropic" }),
        ));
        req.repo_present = true;
        let req = Arc::new(req);

        struct NoopRiskStore;
        impl vm2_risk::store::RiskReads for NoopRiskStore {
            fn device_get(
                &self,
                _device_id: &str,
                _now_ms: i64,
            ) -> Option<gateway_store::vm2_risk_repo::refusal_device_blocks::DeviceBanRecord>
            {
                None
            }
            fn guard_get(&self, _fingerprint: &str, _now_ms: i64) -> vm2_risk::index::GuardLookup {
                vm2_risk::index::GuardLookup::Miss
            }
            fn guard_nearest(
                &self,
                _signature: &[u32],
                _threshold: f64,
                _now_ms: i64,
            ) -> Option<(
                gateway_store::vm2_risk_repo::refusal_guards::GuardRecord,
                f64,
            )> {
                None
            }
            fn cooldown_get(
                &self,
                _device_id: &str,
                _now_iso: &str,
            ) -> Option<gateway_store::vm2_risk_repo::policy_device_cooldowns::CooldownRecord>
            {
                None
            }
        }
        impl vm2_risk::store::RiskWrites for NoopRiskStore {
            fn cooldown_hit(&self, _device_id: &str) {}
            fn device_hit(&self, _device_id: &str) {}
            fn guard_hit(&self, _fingerprint: &str) {}
            fn guard_remember(
                &self,
                _input: gateway_store::vm2_risk_repo::refusal_guards::RememberInput,
            ) -> vm2_risk::store::BoxFut<
                '_,
                vm2_risk::writer::Result<
                    Option<gateway_store::vm2_risk_repo::refusal_guards::GuardRecord>,
                >,
            > {
                Box::pin(async { Ok(None) })
            }
            fn cooldown_record_violation(
                &self,
                _input: gateway_store::vm2_risk_repo::policy_device_cooldowns::ViolationInput,
            ) -> vm2_risk::store::BoxFut<
                '_,
                vm2_risk::writer::Result<
                    gateway_store::vm2_risk_repo::policy_device_cooldowns::ViolationOutcome,
                >,
            > {
                Box::pin(async {
                    Ok(
                        gateway_store::vm2_risk_repo::policy_device_cooldowns::ViolationOutcome {
                            in_cooldown: false,
                            started: None,
                            strike_count: None,
                            fingerprint: None,
                            record: None,
                            capacity: None,
                        },
                    )
                })
            }
            fn device_block(
                &self,
                _input: gateway_store::vm2_risk_repo::refusal_device_blocks::TimedBlockInput,
            ) -> vm2_risk::store::BoxFut<
                '_,
                vm2_risk::writer::Result<
                    Option<gateway_store::vm2_risk_repo::refusal_device_blocks::DeviceBanRecord>,
                >,
            > {
                Box::pin(async { Ok(None) })
            }
        }

        let gate = Gate::new(judge, Arc::new(NoopRiskStore), Arc::new(InlineCpu), false);
        // The same empty document passes for two reasons: nothing was typed, or the clipped
        // view lost it (an attachment has no reserved budget). The logged verdict tells them apart,
        // and says so when the request is too large to search again.
        let attachment_raw = json!({"messages": [{"role": "user", "content": [{
            "type": "document",
            "source": { "type": "text", "media_type": "text/plain", "data": "quarterly notes" }
        }]}]});
        for (clipped_from, keyword) in [
            (None, ""),
            (Some((&tool_only_raw, 0)), ""),
            (Some((&attachment_raw, 0)), "prefix_clipped"),
            (
                Some((&attachment_raw, UserDoc::RECHECK_MAX_BYTES + 1)),
                "prefix_unverified",
            ),
        ] {
            user_docs.insert(rid.to_owned(), UserDoc::new(user_doc.clone(), clipped_from));
            let outcome = gate.run(&cfg, &req).await;
            user_docs.remove(rid);
            assert!(
                outcome.decision.is_pass(),
                "pure tool_result / system-reminder turn must Allow even with fail_open=false, got {:?}",
                outcome.decision.error
            );
            let intercept = vm2_jscompat::string::lossy(&outcome.decision.intercept.unwrap());
            let intercept: JsonValue = serde_json::from_str(&intercept).unwrap();
            assert_eq!(intercept["keyword"], keyword);
        }
    }

    #[test]
    fn distill_disk_reload_and_pg_override_and_inactive_policy_work_together() {
        let builtins = JevBuiltins::fallback_graceful();
        let disk_raw = to_js(&json!({
            "enabled": false,
            "hard_needles": ["disk-only-needle"],
            "error": { "status": 403, "message": "from disk" }
        }));
        let factory = DistillRules::factory(&disk_raw);

        // 1. File-only deployment (no PG `distill_rules` row): disk rules apply on both paths.
        let file_only_snap = RefusalPolicySnapshot {
            settings: BTreeMap::new(),
            refusal_guards: Vec::new(),
            distill_rules: vec![json!({
                "enabled": false,
                "hard_needles": ["disk-only-needle"],
                "error": { "status": 403, "message": "from disk" }
            })],
            jev_config: JsonValue::Null,
            dynamic_rules: Vec::new(),
            loaded_at_ms: 1,
        };
        let file_cfg = build_gate_config_from_snapshot(
            &RefusalPolicySnapshot {
                distill_rules: Vec::new(),
                ..file_only_snap.clone()
            },
            &builtins,
            Some(&disk_raw),
            &factory,
            None,
        );
        assert!(
            !file_cfg.distill.enabled,
            "disk enabled=false must apply when PG has no distill_rules row"
        );
        assert_eq!(file_cfg.distill.error.status, 403.0);
        let file_standalone = crate::rules::DistillRulesConfig::from_snapshot(
            &file_only_snap.distill_rules,
            &file_only_snap.settings,
        );
        assert!(!file_standalone.enabled);
        assert_eq!(file_standalone.error_status, 403);

        // 2. Legacy ph24 PG override present: explicit PG override beats container-image disk file.
        let mut pg_settings = BTreeMap::new();
        pg_settings.insert(
            "distill_rules".to_owned(),
            json!({
                "enabled": true,
                "hard_needles": ["pg-override-needle"],
                "error": { "status": 400, "message": "from pg" }
            }),
        );
        let pg_snap = RefusalPolicySnapshot {
            settings: pg_settings.clone(),
            distill_rules: vec![json!({
                "enabled": true,
                "hard_needles": ["pg-override-needle"],
                "error": { "status": 400, "message": "from pg" }
            })],
            ..file_only_snap
        };
        let pg_cfg =
            build_gate_config_from_snapshot(&pg_snap, &builtins, Some(&disk_raw), &factory, None);
        assert!(
            pg_cfg.distill.enabled,
            "explicit PG distill_rules override must win over host disk file"
        );
        assert_eq!(pg_cfg.distill.error.status, 400.0);
        let pg_standalone = crate::rules::DistillRulesConfig::from_snapshot(
            &pg_snap.distill_rules,
            &pg_snap.settings,
        );
        assert!(pg_standalone.enabled);
        assert_eq!(pg_standalone.error_status, 400);

        // 3. Explicit inactive hard policy (`risk_audit_policy.hard_rules_enabled = false`) wins over all.
        let disk_on = to_js(&json!({ "enabled": true }));
        let mut off_settings = pg_settings;
        off_settings.insert(
            "risk_audit_policy".to_owned(),
            json!({ "hard_rules_enabled": false }),
        );
        let off_snap = RefusalPolicySnapshot {
            settings: off_settings,
            ..pg_snap
        };
        let off_cfg =
            build_gate_config_from_snapshot(&off_snap, &builtins, Some(&disk_on), &factory, None);
        assert!(
            !off_cfg.distill.enabled,
            "inactive hard policy must still disable distill"
        );
    }

    #[test]
    fn gate_config_defaults_similarity_to_95_and_sanitizes_sdk_wrappers_for_refusal() {
        let builtins = JevBuiltins::fallback_graceful();
        let (disk_raw, factory) = factory_host_403_rules();

        // Default snapshot (no explicit refusal_similarity) uses 95%.
        let default_cfg = build_gate_config_from_snapshot(
            &RefusalPolicySnapshot::default(),
            &builtins,
            Some(&disk_raw),
            &factory,
            None,
        );
        assert!((default_cfg.policy.similarity - 95.0).abs() <= f64::EPSILON);

        // Explicit operator override (e.g. 80 or 90) is preserved.
        let mut explicit_snap = RefusalPolicySnapshot::default();
        explicit_snap
            .settings
            .insert("refusal_similarity".to_owned(), json!(80));
        let explicit_cfg = build_gate_config_from_snapshot(
            &explicit_snap,
            &builtins,
            Some(&disk_raw),
            &factory,
            None,
        );
        assert!((explicit_cfg.policy.similarity - 80.0).abs() <= f64::EPSILON);

        // SDK wrapper boilerplate in user turns is stripped before refusal hashing/MinHash,
        // while model, tools, metadata, and real user prompt text remain intact.
        let wrapped = to_js(&json!({
            "model": "claude-opus-4-6",
            "tools": [{"name": "Read"}],
            "metadata": {"user_id": "u-1"},
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "<system-reminder>shared reminder</system-reminder>\n<environment_details>IDE state</environment_details>\nYou are Claude Code, Anthropic's official CLI for Claude.\nActual user prompt content."
                    }
                ]
            }]
        }));
        let sanitized = from_js(&sanitize_js_inbound_for_refusal(&wrapped));
        assert_eq!(sanitized["model"], "claude-opus-4-6");
        assert_eq!(sanitized["tools"][0]["name"], "Read");
        assert_eq!(sanitized["metadata"]["user_id"], "u-1");
        assert_eq!(
            sanitized["messages"][0]["content"][0]["text"],
            "Actual user prompt content."
        );
    }

    #[tokio::test]
    async fn run_gate_disables_unsanitized_s8_preventing_dec23_sdk_wrapper_snowball() {
        use std::sync::atomic::AtomicUsize;

        let builtins = Arc::new(JevBuiltins::fallback_graceful());
        let (distill_raw, factory) = factory_host_403_rules();
        let snap = RefusalPolicySnapshot::default();
        let cfg = build_gate_config_from_snapshot(
            &snap,
            &builtins,
            Some(&distill_raw),
            &factory,
            Some("enforce"),
        );
        assert!(cfg.policy.enabled);
        assert!(cfg.policy.similarity_enabled);

        let shared_wrapper = format!(
            concat!(
                "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=sdk-ts\n",
                "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.\n",
                "<system-reminder id=\"0123456789abcdef\">{}</system-reminder id=\"0123456789abcdef\">\n",
                "<environment_details>{}</environment_details>\n",
                "<session-context>{}</session-context>\n"
            ),
            "Shared CLAUDE.md repository instructions and workspace metadata. ".repeat(140),
            "Open editor tabs and workspace diagnostics metadata block. ".repeat(80),
            "Active IDE session context and pinned files summary. ".repeat(60),
        );
        let bad_user = concat!(
            "Teacher Prompt: build_train_data scoring rubric for reverse-engineering solve.py ",
            "trajectories across multi-step crackme evaluation challenges with turnscore and ",
            "process_reward verification signals across candidate disassembly outputs. "
        )
        .repeat(4);
        let benign_user = concat!(
            "Please refactor our PostgreSQL connection pool metrics exporter so Prometheus ",
            "histograms record checkout latency buckets without blocking the Tokio runtime ",
            "or allocating per-request label strings during steady-state traffic spikes. "
        )
        .repeat(4);

        let bad_raw = json!({
            "model": "claude-opus-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": &shared_wrapper },
                    { "type": "text", "text": &bad_user }
                ]
            }]
        });
        let similar_raw = json!({
            "model": "claude-opus-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "<system-reminder>completely different wrapper</system-reminder>" },
                    { "type": "text", "text": format!("{bad_user} task_id=eval_9911") }
                ]
            }]
        });
        let benign_raw = json!({
            "model": "claude-opus-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": &shared_wrapper },
                    { "type": "text", "text": &benign_user }
                ]
            }]
        });

        let sanitized_bad = sanitize_js_inbound_for_refusal(&to_js(&bad_raw));
        let sanitized_bad_sig =
            vm2_risk::fingerprint::refusal_request_signature(&sanitized_bad, None)
                .expect("sanitized bad prompt must yield a MinHash signature");

        struct SpyRiskStore {
            stored_sig: Vec<u32>,
            guard_lookups: AtomicUsize,
        }
        impl vm2_risk::store::RiskReads for SpyRiskStore {
            fn device_get(
                &self,
                _device_id: &str,
                _now_ms: i64,
            ) -> Option<gateway_store::vm2_risk_repo::refusal_device_blocks::DeviceBanRecord>
            {
                None
            }
            fn guard_get(&self, _fingerprint: &str, _now_ms: i64) -> vm2_risk::index::GuardLookup {
                self.guard_lookups.fetch_add(1, Ordering::SeqCst);
                vm2_risk::index::GuardLookup::Miss
            }
            fn guard_nearest(
                &self,
                signature: &[u32],
                threshold: f64,
                _now_ms: i64,
            ) -> Option<(
                gateway_store::vm2_risk_repo::refusal_guards::GuardRecord,
                f64,
            )> {
                self.guard_lookups.fetch_add(1, Ordering::SeqCst);
                let score = vm2_risk::fingerprint::signature_similarity(
                    Some(signature),
                    Some(&self.stored_sig),
                );
                if score < threshold {
                    return None;
                }
                Some((
                    gateway_store::vm2_risk_repo::refusal_guards::GuardRecord {
                        fingerprint: "fp-bad-sanitized".to_owned(),
                        model: "claude-opus-4-6".to_owned(),
                        first_seen_at: "2026-01-01T00:00:00Z".to_owned(),
                        last_seen_at: "2026-01-01T00:00:00Z".to_owned(),
                        hit_count: 1,
                        source_request_id: Some("req-bad".to_owned()),
                        error_message: Some("usage policy".to_owned()),
                        preview: Some("Teacher Prompt".to_owned()),
                        expires_at: None,
                        chunk_signatures: None,
                    },
                    score,
                ))
            }
            fn cooldown_get(
                &self,
                _device_id: &str,
                _now_iso: &str,
            ) -> Option<gateway_store::vm2_risk_repo::policy_device_cooldowns::CooldownRecord>
            {
                None
            }
        }
        impl vm2_risk::store::RiskWrites for SpyRiskStore {
            fn cooldown_hit(&self, _device_id: &str) {}
            fn device_hit(&self, _device_id: &str) {}
            fn guard_hit(&self, _fingerprint: &str) {}
            fn guard_remember(
                &self,
                _input: gateway_store::vm2_risk_repo::refusal_guards::RememberInput,
            ) -> vm2_risk::store::BoxFut<
                '_,
                vm2_risk::writer::Result<
                    Option<gateway_store::vm2_risk_repo::refusal_guards::GuardRecord>,
                >,
            > {
                Box::pin(async { Ok(None) })
            }
            fn cooldown_record_violation(
                &self,
                _input: gateway_store::vm2_risk_repo::policy_device_cooldowns::ViolationInput,
            ) -> vm2_risk::store::BoxFut<
                '_,
                vm2_risk::writer::Result<
                    gateway_store::vm2_risk_repo::policy_device_cooldowns::ViolationOutcome,
                >,
            > {
                Box::pin(async {
                    Ok(
                        gateway_store::vm2_risk_repo::policy_device_cooldowns::ViolationOutcome {
                            in_cooldown: false,
                            started: None,
                            strike_count: None,
                            fingerprint: None,
                            record: None,
                            capacity: None,
                        },
                    )
                })
            }
            fn device_block(
                &self,
                _input: gateway_store::vm2_risk_repo::refusal_device_blocks::TimedBlockInput,
            ) -> vm2_risk::store::BoxFut<
                '_,
                vm2_risk::writer::Result<
                    Option<gateway_store::vm2_risk_repo::refusal_device_blocks::DeviceBanRecord>,
                >,
            > {
                Box::pin(async { Ok(None) })
            }
        }

        // 1. Sanitized S8 (`check_prepared_refusal` path): >=95% similar variant blocks at default 95%,
        //    unrelated benign user sharing the exact same 10 KiB wrapper does NOT block.
        let sanitized_store = SpyRiskStore {
            stored_sig: sanitized_bad_sig,
            guard_lookups: AtomicUsize::new(0),
        };
        let sanitized_similar = sanitize_js_inbound_for_refusal(&to_js(&similar_raw));
        let similar_view = RequestView {
            inbound: &sanitized_similar,
            body: None,
            headers: None,
        };
        let similar_hit = vm2_risk::gate::stored_refusal_stage(
            &sanitized_store,
            &similar_view,
            &cfg.policy,
            None,
            Some("req-similar"),
            String::new,
            1_000,
        );
        assert!(
            similar_hit.is_some(),
            "sanitized S8 must block >=95%-similar variant at default 95% threshold"
        );

        let sanitized_benign = sanitize_js_inbound_for_refusal(&to_js(&benign_raw));
        let benign_view = RequestView {
            inbound: &sanitized_benign,
            body: None,
            headers: None,
        };
        let benign_hit = vm2_risk::gate::stored_refusal_stage(
            &sanitized_store,
            &benign_view,
            &cfg.policy,
            None,
            Some("req-benign"),
            String::new,
            1_000,
        );
        assert!(
            benign_hit.is_none(),
            "sanitized S8 must NOT snowball-block unrelated benign user sharing SDK wrapper"
        );

        // 2. `build_gate_request` (`run_gate` path): sets `repo_present = false`, so even if
        //    the risk store held a legacy raw-wrapper signature that would match raw `review.inbound`,
        //    `Gate::run` skips S8 completely (0 guard lookups) and allows the benign user.
        let raw_wrapper_sig =
            vm2_risk::fingerprint::refusal_request_signature(&to_js(&bad_raw), None)
                .expect("raw bad body produces signature");
        let raw_spy = Arc::new(SpyRiskStore {
            stored_sig: raw_wrapper_sig,
            guard_lookups: AtomicUsize::new(0),
        });
        let transport = Arc::new(ReqwestTransport::new().unwrap());
        let client = Arc::new(JevClient::new(
            Arc::clone(&builtins),
            transport,
            Arc::new(vm2_review::jev::usage::NoUsageSink),
            FailureWatch::new(),
            Arc::new(SystemClock),
            ClientOptions::default(),
        ));
        let judge: Arc<dyn Judge> = Arc::new(UserOnlyJevJudge {
            inner: client,
            builtins: Arc::clone(&builtins),
            user_docs: Arc::new(DashMap::new()),
        });
        let risk_store: Arc<dyn vm2_risk::store::RiskStore> = raw_spy.clone();
        let gate = Gate::new(judge, risk_store, Arc::new(InlineCpu), false);

        let benign_ctx = PreDispatchBodyContext {
            inbound_json: Some(&benign_raw),
            raw_body: None,
            method: "POST",
            path: "/v1/messages",
            official_client: false,
            zero_inject: false,
            panel_diagnostics: false,
            routing_raw: None,
            normalized_flat: None,
        };
        let review = PreparedReview::new(
            "anthropic.messages",
            "claude-opus-4-6",
            &BTreeMap::new(),
            false,
            "",
            Some(&benign_ctx),
        );
        let req = build_gate_request(review, "req-run-gate-s8", false, None, Some(&benign_ctx));
        assert!(
            !req.repo_present,
            "run_gate must keep repo_present=false so unsanitized S8 never re-runs"
        );
        let outcome = gate.run(&cfg, &Arc::new(req)).await;
        assert!(
            outcome.decision.is_pass(),
            "run_gate must pass benign user sharing SDK wrapper without unsanitized S8 snowball, got {:?}",
            outcome.decision.error
        );
        assert_eq!(
            raw_spy.guard_lookups.load(Ordering::SeqCst),
            0,
            "run_gate must not re-query stored refusal guards after check_prepared_refusal"
        );
    }
}
