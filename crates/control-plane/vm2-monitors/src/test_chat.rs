//! `runVmTestChat` (admin/vm-test-chat.mjs:1107): the per-slot request the test schedule
//! (`runTest`) and the health probe (`runChat`, with `x-kin-health-real: 1`) send.
//!
//! - Claude slots validate the Claude credential, bound proxy, and Claude model policy, then build
//!   plain gateway inbound (`POST /v1/messages`, master key, `x-kin-vm: <id>`,
//!   `kin-console-test/1.0`, stream, thinking off unless the model is adaptive-only).
//! - Codex/GPT slots validate the Codex credential, bound proxy, and GPT model policy (including
//!   `-fast` alias resolution), then build OpenAI Responses inbound (`POST /v1/responses`,
//!   `codex_cli_rs/<version> (linux x86_64)`, `x-codex-installation-id`, `session-id`,
//!   `reasoning.effort`, `store: false`, `stream: true`) and parse Responses SSE/JSON replies.
//!
//! Both paths send through [`ChatTransport`] (vm2d: the in-process data plane entry; Node: a
//! loopback HTTP request) and turn the reply into Node's result object.

use serde_json::{Map, Value, json};
use vm2_sched_helpers::dataplane::model_policy::ModelPolicy;
use vm2_slotjobs::world::BoxFut;

use crate::js::{number, path, present, string, trim, truthy};

const DEFAULT_PROMPT: &str = "hello";
const DEFAULT_MAX_TOKENS: f64 = 64.0;
pub const TEST_USER_AGENT: &str = "kin-console-test/1.0";
pub const CODEX_CATALOG_ORIGINATOR: &str = "codex_cli_rs";
pub const CODEX_CATALOG_DEFAULT_VERSION: &str = "0.180.0";
pub const DEFAULT_CODEX_REASONING_EFFORT: &str = "medium";

/// One request handed to the transport (Node `postV1Loopback` arguments).
#[derive(Clone, Debug, PartialEq)]
pub struct ChatRequest {
    pub path: &'static str,
    /// Header name → value, in Node's spread order (later keys win; names lower-case).
    pub headers: Vec<(String, String)>,
    pub body: Value,
    pub timeout_ms: u64,
}

/// The reply as `consumeMessagesResponse` sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatReply {
    pub status: u16,
    /// Lower-cased header names.
    pub headers: Map<String, Value>,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// The data plane entry (vm2d) or a scripted fake (tests).
pub trait ChatTransport: Send + Sync {
    /// `Err` = the request itself failed (`aborted` when the timeout fired).
    fn send<'a>(&'a self, req: &'a ChatRequest) -> BoxFut<'a, Result<ChatReply, TransportError>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransportError {
    pub aborted: bool,
    pub code: String,
    pub message: String,
}

/// What the run needs from outside the request (all synchronous reads).
pub struct ChatInputs<'a> {
    pub vm: Option<&'a Value>,
    pub vm_id: &'a str,
    pub routing: &'a Value,
    pub policy: &'a ModelPolicy,
    /// Live GPT model policy document (`gpt_model_policy`) used by Codex slots.
    pub gpt_policy: Option<&'a Value>,
    pub api_key: &'a str,
    pub model: &'a str,
    pub prompt: &'a str,
    pub max_tokens: Option<&'a Value>,
    /// Optional Codex reasoning effort (`reasoning_effort` / `effort`).
    pub reasoning_effort: Option<&'a str>,
    pub timeout_ms: Option<&'a Value>,
    pub extra_headers: &'a [(&'a str, &'a str)],
    pub now: &'a (dyn Fn() -> i64 + Send + Sync),
    /// `listTestableModels(platform)[0]?.id` when no model was given.
    pub default_model: Option<&'a str>,
    /// Pre-resolved Codex credential presence (`codex-credentials.json` + `vm.codex`).
    pub codex_has_credential: Option<bool>,
    /// Pre-resolved Codex catalog client version (or error code such as `invalid_catalog_version`).
    pub codex_catalog_version: Option<Result<&'a str, &'a str>>,
    /// Require terminal `status: completed` / `response.completed` on `/v1/responses` (preheat).
    pub require_codex_terminal: bool,
    /// Optional extra content blocks appended to the Codex Responses user message (e.g. `input_audio`).
    pub extra_input_content: Option<&'a [Value]>,
    /// Skip `gpt_model_policy` enabled-list check for internal probe models (still requires `is_gpt`).
    pub skip_model_policy_check: bool,
    /// Optional cap on returned `text` length in UTF-16 code units (defaults to 4000).
    pub max_text_chars: Option<usize>,
}

fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { string(v) } else { String::new() }
}

/// `credentialModeOfVm` / `testChatCredentialMode` (Claude or Codex).
pub fn credential_mode(vm: &Value) -> &'static str {
    if vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(vm)) {
        return "codex";
    }
    let c = vm.get("claude");
    let typed = [path(c, &["type"]), path(c, &["mode"])]
        .iter()
        .copied()
        .find(|v| truthy(*v))
        .flatten()
        .cloned();
    let oauth = json!({
        "type": typed,
        "mode": path(c, &["mode"]).cloned(),
        "scope": path(c, &["scope"]).cloned(),
        "scopes": path(c, &["scopes"]).cloned(),
        "flavor": path(c, &["flavor"]).cloned(),
        "source": path(c, &["source"]).cloned(),
    });
    let inferred = vm2_oauth::mode::credential_mode_from_oauth(&oauth);
    if matches!(inferred, "setup-token" | "official-setup-token" | "apikey") {
        return inferred;
    }
    let raw = [
        vm.get("credential_mode"),
        path(c, &["mode"]),
        vm.get("claude_mode"),
    ]
    .iter()
    .copied()
    .find(|v| truthy(*v))
    .flatten()
    .map(|v| string(Some(v)))
    .unwrap_or_default();
    vm2_oauth::mode::normalize_credential_mode(&raw)
}

/// `isGptTestModel(model)`.
fn is_gpt(id: &str) -> bool {
    let s = trim(id).to_lowercase();
    s.starts_with("gpt")
        && ![
            "whisper",
            "tts-",
            "dall-e",
            "chatgpt-image",
            "gpt-image",
            "text-embedding",
            "text-moderation",
            "omni-moderation",
            "davinci",
            "babbage",
            "curie",
        ]
        .iter()
        .any(|p| s.starts_with(p))
}

/// `validateOfficialModel(model)` over the policy catalog (`catalog_mode` policy_only / worker
/// fed through `ids`): `Ok(canonical)` or the error object.
pub fn validate_official_model(
    policy: &ModelPolicy,
    model: &str,
    ids: &[String],
) -> Result<String, Value> {
    let m = trim(model).to_owned();
    if m.is_empty() {
        return Err(
            json!({ "message": "model is required. Use a model from the gateway model catalog.", "type": "invalid_request_error", "code": "model_required" }),
        );
    }
    let popped = m
        .split('/')
        .rfind(|p| !p.is_empty())
        .unwrap_or(&m)
        .to_owned();
    let bare = canonicalize_dotted(
        vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(&popped),
    );
    let lower = bare.to_lowercase();
    let foreign = ["gemini", "deepseek", "mistral", "grok", "text-", "davinci"]
        .iter()
        .any(|p| lower.starts_with(p))
        || (["gpt-", "o1", "o3", "o4"]
            .iter()
            .any(|p| lower.starts_with(p))
            && !is_gpt(&bare));
    if foreign {
        return Err(
            json!({ "message": format!("model '{m}' is not supported. Only official Claude and Codex models are accepted."), "type": "invalid_request_error", "code": "model_not_supported", "param": "model" }),
        );
    }
    let resolved = resolve_catalog_model(policy, &m, ids);
    match resolved {
        Some(id) => {
            if policy.entry(&id).get("enabled") == Some(&Value::Bool(false)) {
                return Err(
                    json!({ "message": format!("model '{m}' is disabled by gateway model policy."), "type": "invalid_request_error", "code": "model_disabled", "param": "model" }),
                );
            }
            Ok(id)
        }
        None => Err(
            json!({ "message": format!("model '{m}' is not recognized by the gateway model catalog. Request rejected; no hop."), "type": "invalid_request_error", "code": "model_not_supported", "param": "model" }),
        ),
    }
}

fn canonicalize_dotted(s: &str) -> String {
    if !s.to_lowercase().starts_with("claude-") {
        return s.to_owned();
    }
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit()
            && c.get(i + 1) == Some(&'.')
            && c.get(i + 2).is_some_and(char::is_ascii_digit)
        {
            out.push(c[i]);
            out.push('-');
            i += 2;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

fn model_rank(id: &str) -> Vec<i64> {
    let lower = id.to_lowercase();
    let mut body = id;
    for f in ["opus", "sonnet", "haiku", "fable", "mythos", "3"] {
        let p = format!("claude-{f}-");
        if lower.starts_with(&p) {
            body = &id[p.len()..];
            break;
        }
    }
    body.split(['-', '.'])
        .map(|p| {
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
                p.parse().unwrap_or(-1)
            } else {
                -1
            }
        })
        .collect()
}

fn cmp_rank(a: &str, b: &str) -> std::cmp::Ordering {
    let (ra, rb) = (model_rank(a), model_rank(b));
    for i in 0..ra.len().max(rb.len()) {
        let (da, db) = (*ra.get(i).unwrap_or(&-1), *rb.get(i).unwrap_or(&-1));
        if da != db {
            return db.cmp(&da);
        }
    }
    std::cmp::Ordering::Equal
}

fn undated(id: &str) -> &str {
    let b = id.as_bytes();
    if b.len() > 9 && b[b.len() - 9] == b'-' && b[b.len() - 8..].iter().all(u8::is_ascii_digit) {
        &id[..id.len() - 9]
    } else {
        id
    }
}

fn latest_undated(raw: &str, ids: &[String]) -> Option<String> {
    let lower = raw.to_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mut hits: Vec<&String> = ids
        .iter()
        .filter(|id| undated(id).to_lowercase() == lower)
        .collect();
    hits.sort_by(|a, b| cmp_rank(a, b));
    hits.first().map(|s| (*s).clone())
}

fn policy_alias_to_catalog(policy: &ModelPolicy, raw: &str, ids: &[String]) -> Option<String> {
    let lower = raw.to_lowercase();
    let mut cands: Vec<String> = Vec::new();
    if let Some(t) = policy
        .doc()
        .pointer(&format!(
            "/aliases/{}",
            lower.replace('~', "~0").replace('/', "~1")
        ))
        .filter(|v| truthy(Some(v)))
    {
        cands.push(string(Some(t)));
    }
    if let Some(ms) = policy.doc().get("models").and_then(Value::as_object) {
        for (id, cfg) in ms {
            if id.to_lowercase() == lower {
                cands.push(id.clone());
            }
            if cfg
                .get("aliases")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| string(Some(x)).to_lowercase() == lower))
            {
                cands.push(id.clone());
            }
        }
    }
    for c in cands {
        if let Some(x) = ids.iter().find(|x| x.to_lowercase() == c.to_lowercase()) {
            return Some(x.clone());
        }
        if let Some(d) = latest_undated(&c, ids) {
            return Some(d);
        }
    }
    None
}

/// `resolveCatalogModel(raw, ids)` → the catalog id.
fn resolve_catalog_model(policy: &ModelPolicy, raw: &str, ids: &[String]) -> Option<String> {
    let m = trim(raw);
    let popped = m.split('/').rfind(|p| !p.is_empty()).unwrap_or(m);
    let bare = canonicalize_dotted(
        vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(popped),
    );
    let lower = bare.to_lowercase();
    if lower == "auto" {
        return Some("auto".into());
    }
    if ["sonnet", "opus", "haiku", "fable"].contains(&lower.as_str()) {
        if lower == "opus" {
            if let Some(p) = policy_alias_to_catalog(policy, &lower, ids) {
                return Some(p);
            }
        }
        let mut pref: Vec<&String> = ids
            .iter()
            .filter(|id| {
                let l = id.to_lowercase();
                l.starts_with(&format!("claude-{lower}-"))
                    && !l.ends_with("-fast")
                    && !l.ends_with("-latest")
                    && !has_v_suffix(&l)
            })
            .collect();
        pref.sort_by(|a, b| cmp_rank(a, b));
        if let Some(x) = pref.first() {
            return Some((*x).clone());
        }
    }
    let id = if lower.starts_with("claude-") {
        bare.clone()
    } else {
        vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(m).to_owned()
    };
    if ids.iter().any(|x| x.to_lowercase() == id.to_lowercase()) {
        return Some(id);
    }
    if let Some(d) = latest_undated(&id, ids) {
        return Some(d);
    }
    policy_alias_to_catalog(policy, &id, ids)
}

fn has_v_suffix(l: &str) -> bool {
    l.rfind("-v").is_some_and(|i| {
        let t = &l[i + 2..];
        !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())
    })
}

/// `extractText(body)`.
fn extract_text(body: Option<&Value>) -> String {
    let Some(b) = body.filter(|b| b.is_object()) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if let Some(Value::Array(blocks)) = b.get("content") {
        for blk in blocks {
            if !blk.is_object() {
                continue;
            }
            if blk.get("type") == Some(&json!("text")) && truthy(blk.get("text")) {
                parts.push(string(blk.get("text")));
            } else if blk.get("type") == Some(&json!("thinking")) && truthy(blk.get("thinking")) {
                parts.push(format!(
                    "[thinking] {}",
                    vm2_core::jscompat_local::utf16_prefix(&string(blk.get("thinking")), 200)
                ));
            }
        }
    }
    if !parts.is_empty() {
        return parts.join("\n");
    }
    if let Some(Value::String(s)) = b.get("output_text").filter(|v| truthy(Some(v))) {
        return s.clone();
    }
    let responses_text = extract_responses_text(b);
    if !responses_text.is_empty() {
        return responses_text;
    }
    if let Some(e @ Value::Object(_)) = b.get("error") {
        let bits: Vec<String> = ["message", "type", "code"]
            .iter()
            .filter_map(|k| {
                e.get(*k)
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string(Some(v)))
            })
            .filter(|s| s != "Error")
            .collect();
        if !bits.is_empty() {
            return bits.join(" · ");
        }
        return vm2_core::jscompat_local::utf16_prefix(&e.to_string(), 800).to_owned();
    }
    if let Some(Value::String(s)) = b.get("message") {
        if !s.is_empty() && s != "Error" {
            return s.clone();
        }
    }
    vm2_core::jscompat_local::utf16_prefix(&b.to_string(), 800).to_owned()
}

fn has_word(hay: &str, words: &[&str]) -> bool {
    let l = hay.to_lowercase();
    words.iter().any(|w| l.contains(w))
}

/// `extractError(result, { wrapHop })`.
fn extract_error(
    status: u16,
    headers: &Map<String, Value>,
    body: Option<&Value>,
    wrap_hop: bool,
) -> Value {
    let err = body
        .and_then(|b| b.get("error"))
        .filter(|e| e.is_object())
        .cloned()
        .unwrap_or(json!({}));
    let h = |k: &str| headers.get(k).filter(|v| truthy(Some(v))).cloned();
    let retry = h("retry-after").or_else(|| h("anthropic-ratelimit-requests-reset"));
    let request_id = h("request-id")
        .or_else(|| h("x-request-id"))
        .or_else(|| err.get("request_id").filter(|v| truthy(Some(v))).cloned());
    let mut message = extract_text(body);
    if message.is_empty() {
        message = "upstream error".into();
    }
    let code = str_or_empty(err.get("code"));
    let blob = format!("{code}{message}");
    let lb = blob.to_lowercase();
    if !wrap_hop
        && (lb.contains("enoent")
            || lb.contains("bin_missing")
            || lb.contains("codex-kernel")
            || lb.contains("codex_kernel"))
    {
        message = "Codex 内核未就绪（GPT 实例使用独立 Codex kernel，不走 cli-hop）。".into();
    } else if wrap_hop
        && (lb.contains("glibc_2.38")
            || lb.contains("glibc_2.39")
            || lb.contains("glibc 2.36")
            || (lb.contains("ld-linux") && lb.contains("not found")))
    {
        message = "本地 cli-hop 内核未就绪：当前系统 Debian 12 / glibc 2.36 不兼容该内核版本；为避免触发 OAuth 额外计费未降级直连。".into();
    } else if wrap_hop
        && has_word(
            &blob,
            &[
                "rust_unavailable",
                "bin_missing",
                "kernel_binary",
                "kernel_start_failed",
                "kernel_health",
                "kernel.sock",
            ],
        )
    {
        message = "本地 cli-hop 内核未就绪，请检查实例运行状态或尝试「恢复服务」；为避免触发 OAuth 额外计费未降级直连。".into();
    } else if wrap_hop && has_word(&blob, &["no free slot", "slot_busy"]) {
        message =
            "实例本地并发已占满（非 Anthropic 上游故障），通常因前序中断会话尚未释放并发位所致。"
                .into();
    } else if wrap_hop
        && lb.contains("provider error:")
        && lb[lb.find("provider error:").unwrap()..].contains("connection error")
    {
        message =
            "实例本地内核连接失败（非 Anthropic 上游故障），已清理异常进程，可直接重试。".into();
    } else if status == 429
        && (message == "Error"
            || message.to_lowercase().contains("rate_limit")
            || message == "upstream error")
    {
        message = if wrap_hop {
            "上游返回 429 限流（OAuth 额外计费限制或当前模型额度耗尽）。"
        } else {
            "上游返回 429 限流。"
        }
        .into();
    }
    let slot_busy = has_word(&blob, &["no free slot", "slot_busy"]);
    let wrap_conn = (lb.contains("provider error:")
        && lb[lb.find("provider error:").unwrap()..].contains("connection error"))
        || lb.contains("wrap_connection_error");
    let ty = err
        .get("type")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            json!(if status == 429 {
                "rate_limit_error"
            } else if slot_busy {
                "overloaded_error"
            } else if wrap_conn {
                "api_error"
            } else {
                "upstream_error"
            })
        });
    let cd = err
        .get("code")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            json!(if status == 429 {
                "upstream_rate_limit"
            } else if slot_busy {
                "slot_busy"
            } else if wrap_conn {
                "wrap_connection_error"
            } else {
                "upstream_error"
            })
        });
    let mut out = Map::new();
    out.insert("type".into(), ty);
    out.insert("code".into(), cd);
    out.insert("message".into(), json!(message));
    if let Some(r) = retry {
        out.insert("retry_after".into(), r);
    }
    if let Some(r) = request_id {
        out.insert("request_id".into(), r);
    }
    if status != 0 {
        out.insert("status".into(), json!(status));
    }
    if truthy(err.get("message")) && string(err.get("message")) != message {
        out.insert(
            "upstream_message".into(),
            json!(vm2_core::jscompat_local::utf16_prefix(
                &string(err.get("message")),
                400
            )),
        );
    }
    Value::Object(out)
}

/// `consumeMessagesResponse(res)` → (ok, status, headers, body, text, usage, stop_reason, model, vm_id).
struct Consumed {
    ok: bool,
    status: u16,
    headers: Map<String, Value>,
    body: Value,
    text: String,
    usage: Value,
    stop_reason: Value,
    model: Value,
    vm_id: Value,
}

fn consume(reply: &ChatReply) -> Consumed {
    let text_body = String::from_utf8_lossy(&reply.body).into_owned();
    let st = reply.status;
    if !(200..300).contains(&st) {
        // Node: `res.json()` fails, the stream is spent, `res.text()` throws → the fixed message.
        let body = serde_json::from_str::<Value>(&text_body)
            .unwrap_or_else(|_| json!({ "error": { "message": "upstream error" } }));
        return Consumed {
            ok: false,
            status: st,
            headers: reply.headers.clone(),
            body,
            text: String::new(),
            usage: Value::Null,
            stop_reason: Value::Null,
            model: Value::Null,
            vm_id: Value::Null,
        };
    }
    let ct = reply.content_type.to_lowercase();
    if !ct.contains("text/event-stream") && !ct.contains("text/plain") {
        let body = serde_json::from_str::<Value>(&text_body).unwrap_or(Value::Null);
        let text: String = body
            .get("content")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|b| b.get("type") == Some(&json!("text")))
                    .map(|b| str_or_empty(b.get("text")))
                    .collect()
            })
            .unwrap_or_default();
        return Consumed {
            ok: true,
            status: st,
            headers: reply.headers.clone(),
            text,
            usage: body
                .get("usage")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            stop_reason: body
                .get("stop_reason")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            model: body
                .get("model")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            vm_id: path(Some(&body), &["kin", "vm_id"])
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            body,
        };
    }
    let mut blocks: Vec<Value> = Vec::new();
    let mut usage: Option<Map<String, Value>> = None;
    let (mut stop_reason, mut stop_seq, mut model, mut msg_id, mut last_err) = (
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        None::<Value>,
    );
    for line in text_body.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(raw) = line.strip_prefix("data:") else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() || raw == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if !ev.is_object() {
            continue;
        }
        let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "message_start" {
            if let Some(m) = ev.get("message").filter(|v| truthy(Some(v))) {
                if truthy(m.get("id")) {
                    msg_id = m["id"].clone();
                }
                if let Some(Value::Object(u)) = m.get("usage") {
                    let mut cur = usage.take().unwrap_or_default();
                    cur.extend(u.clone());
                    usage = Some(cur);
                }
                if truthy(m.get("model")) {
                    model = m["model"].clone();
                }
            }
        }
        if ty == "message_delta" {
            if let Some(d) = ev.get("delta") {
                if truthy(d.get("stop_reason")) {
                    stop_reason = d["stop_reason"].clone();
                }
                if d.as_object()
                    .is_some_and(|m| m.contains_key("stop_sequence"))
                {
                    stop_seq = d["stop_sequence"].clone();
                }
            }
            if let Some(Value::Object(u)) = ev.get("usage") {
                let mut cur = usage.take().unwrap_or_default();
                cur.extend(u.clone());
                usage = Some(cur);
            }
        }
        let idx = number(ev.get("index"));
        let i = if idx.is_finite() && idx >= 0.0 {
            idx as usize
        } else {
            usize::MAX
        };
        if ty == "content_block_start" && truthy(ev.get("content_block")) && i != usize::MAX {
            if blocks.len() <= i {
                blocks.resize(i + 1, Value::Null);
            }
            blocks[i] = ev["content_block"].clone();
        } else if ty == "content_block_delta" && i != usize::MAX {
            if blocks.len() <= i {
                blocks.resize(i + 1, Value::Null);
            }
            let mut b = if blocks[i].is_object() {
                blocks[i].clone()
            } else {
                json!({})
            };
            let d = ev.get("delta").cloned().unwrap_or(json!({}));
            match d.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    b["text"] = json!(format!(
                        "{}{}",
                        str_or_empty(b.get("text")),
                        str_or_empty(d.get("text"))
                    ))
                }
                Some("thinking_delta") => {
                    b["thinking"] = json!(format!(
                        "{}{}",
                        str_or_empty(b.get("thinking")),
                        str_or_empty(d.get("thinking"))
                    ))
                }
                Some("signature_delta") if truthy(d.get("signature")) => {
                    b["signature"] = d["signature"].clone()
                }
                _ => {}
            }
            blocks[i] = b;
        } else if ty == "error" {
            last_err = Some(
                ev.get("error")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(ev.clone()),
            );
        }
    }
    let compact: Vec<Value> = blocks.into_iter().filter(|b| truthy(Some(b))).collect();
    let text: String = compact
        .iter()
        .filter(|b| b.get("type") == Some(&json!("text")))
        .map(|b| str_or_empty(b.get("text")))
        .collect();
    let usage_v = usage.map(Value::Object).unwrap_or(Value::Null);
    if let Some(e) = last_err {
        return Consumed {
            ok: false,
            status: st,
            headers: reply.headers.clone(),
            body: json!({ "error": e }),
            text,
            usage: usage_v,
            stop_reason,
            model,
            vm_id: Value::Null,
        };
    }
    Consumed {
        ok: true,
        status: st,
        headers: reply.headers.clone(),
        body: json!({ "id": msg_id, "type": "message", "role": "assistant", "model": model, "content": compact, "stop_reason": stop_reason, "stop_sequence": stop_seq, "usage": usage_v }),
        text,
        usage: usage_v,
        stop_reason,
        model,
        vm_id: Value::Null,
    }
}

fn extract_responses_text(body: &Value) -> String {
    let Some(obj) = body.as_object() else {
        return String::new();
    };
    if let Some(s) = obj.get("output_text").and_then(Value::as_str) {
        if !s.is_empty() {
            return s.to_owned();
        }
    }
    let Some(items) = obj.get("output").and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in items {
        let Some(content) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for c in content {
            let ty = c.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(ty, "output_text" | "text") {
                if let Some(t) = c.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        parts.push(t.to_owned());
                    }
                }
            }
        }
    }
    parts.join("")
}

fn terminal_responses_failure(code: &str, message: String, mut base: Consumed) -> Consumed {
    let mut body = match std::mem::replace(&mut base.body, Value::Null) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    body.insert(
        "error".into(),
        json!({ "type": "terminal_error", "code": code, "message": message }),
    );
    base.ok = false;
    base.body = Value::Object(body);
    base
}

// Test chat normally renders all text. A graded probe must exclude intermediate commentary.
fn final_message(item: &Value) -> Option<String> {
    if item["type"].as_str().is_some_and(|t| t != "message")
        || item["role"].as_str().is_some_and(|r| r != "assistant")
        || item["phase"].as_str().is_some_and(|p| p != "final_answer")
        || item["status"].as_str().is_some_and(|s| s != "completed")
    {
        return None;
    }
    let content = item["content"].as_array()?;
    Some(
        content
            .iter()
            .filter(|part| part["type"] == "output_text")
            .filter_map(|part| part["text"].as_str())
            .collect(),
    )
}

fn final_response_text(response: &Value) -> Option<String> {
    if let Some(output) = response["output"]
        .as_array()
        .filter(|items| !items.is_empty())
    {
        // Structured output is authoritative even if it contains only reasoning or a refusal.
        return Some(
            output
                .iter()
                .rev()
                .find_map(final_message)
                .unwrap_or_default(),
        );
    }
    response["output_text"].as_str().map(str::to_owned)
}

/// `consumeResponsesResponse(res, { requireTerminal })`.
fn consume_responses(reply: &ChatReply, require_terminal: bool, final_only: bool) -> Consumed {
    let text_body = String::from_utf8_lossy(&reply.body).into_owned();
    let st = reply.status;
    if !(200..300).contains(&st) {
        let body = serde_json::from_str::<Value>(&text_body).unwrap_or_else(|_| {
            let msg = if text_body.is_empty() {
                "upstream error"
            } else {
                &text_body
            };
            json!({ "error": { "message": msg } })
        });
        return Consumed {
            ok: false,
            status: st,
            headers: reply.headers.clone(),
            body,
            text: String::new(),
            usage: Value::Null,
            stop_reason: Value::Null,
            model: Value::Null,
            vm_id: Value::Null,
        };
    }
    let ct = reply.content_type.to_lowercase();
    if !ct.contains("text/event-stream") && !ct.contains("text/plain") {
        let body = serde_json::from_str::<Value>(&text_body).unwrap_or(Value::Null);
        let text = if final_only {
            final_response_text(&body).unwrap_or_default()
        } else {
            extract_responses_text(&body)
        };
        let usage = body
            .get("usage")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null);
        let stop_reason = body
            .get("status")
            .or_else(|| body.get("stop_reason"))
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null);
        let model = body
            .get("model")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null);
        let vm_id = path(Some(&body), &["kin", "vm_id"])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null);
        if require_terminal {
            let raw_st = body.get("status").and_then(Value::as_str).unwrap_or("");
            if raw_st != "completed" || truthy(body.get("error")) {
                let (code, msg) = if raw_st == "incomplete" {
                    (
                        "response_incomplete",
                        "upstream response ended incomplete".to_owned(),
                    )
                } else if !raw_st.is_empty() {
                    (
                        "response_not_completed",
                        format!("upstream response status={raw_st}"),
                    )
                } else {
                    (
                        "no_terminal_event",
                        "upstream JSON missing status=completed".to_owned(),
                    )
                };
                return terminal_responses_failure(
                    code,
                    msg,
                    Consumed {
                        ok: false,
                        status: st,
                        headers: reply.headers.clone(),
                        body,
                        text,
                        usage,
                        stop_reason,
                        model,
                        vm_id: Value::Null,
                    },
                );
            }
        }
        return Consumed {
            ok: true,
            status: st,
            headers: reply.headers.clone(),
            body,
            text,
            usage,
            stop_reason,
            model,
            vm_id,
        };
    }

    let mut text = String::new();
    let mut usage = Value::Null;
    let mut model = Value::Null;
    let mut response_id = Value::Null;
    let mut last_err: Option<Value> = None;
    let mut stop_reason = Value::Null;
    let mut saw_completed_terminal = false;
    let mut final_item = None;
    let mut terminal_fail: Option<(&'static str, String)> = None;

    for line in text_body.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(raw) = line.strip_prefix("data:") else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() || raw == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(raw) else {
            if final_only {
                terminal_fail = Some(("response_incomplete", "invalid SSE data".into()));
            }
            continue;
        };
        if !ev.is_object() {
            continue;
        }
        let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if final_only {
            if saw_completed_terminal {
                terminal_fail = Some(("response_incomplete", "data after completion".into()));
            }
            if ty == "response.output_item.added" && ev["item"]["type"] == "message" {
                // Do not fall back to partial deltas from an unfinished message.
                final_item = Some(String::new());
            }
            if ty == "response.output_item.done" && ev["item"]["type"] == "message" {
                final_item = Some(final_message(&ev["item"]).unwrap_or_default());
            }
        }
        if ty == "response.output_text.delta" {
            let delta = ev
                .get("delta")
                .and_then(Value::as_str)
                .or_else(|| ev.get("text").and_then(Value::as_str))
                .unwrap_or("");
            text.push_str(delta);
            continue;
        }
        if ty == "response.incomplete" {
            if require_terminal {
                terminal_fail = Some((
                    "response_incomplete",
                    "upstream response.incomplete".to_owned(),
                ));
            }
            if let Some(resp) = ev.get("response").filter(|v| v.is_object()) {
                if truthy(resp.get("id")) {
                    response_id = resp["id"].clone();
                }
                if truthy(resp.get("model")) {
                    model = resp["model"].clone();
                }
                if truthy(resp.get("usage")) {
                    usage = resp["usage"].clone();
                }
                stop_reason = resp
                    .get("status")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| json!("incomplete"));
                continue;
            }
        }
        if ty == "response.completed" {
            if let Some(resp) = ev.get("response").filter(|v| v.is_object()) {
                if truthy(resp.get("id")) {
                    response_id = resp["id"].clone();
                }
                if truthy(resp.get("model")) {
                    model = resp["model"].clone();
                }
                if truthy(resp.get("usage")) {
                    usage = resp["usage"].clone();
                }
                if final_only {
                    if let Some(final_text) =
                        final_response_text(resp).or_else(|| final_item.take())
                    {
                        text = final_text;
                    }
                } else if text.is_empty() {
                    text = extract_responses_text(resp);
                }
                let raw_status = resp.get("status").and_then(Value::as_str).unwrap_or("");
                stop_reason = if raw_status.is_empty() {
                    json!("completed")
                } else {
                    json!(raw_status)
                };
                if require_terminal {
                    if raw_status == "completed" && !truthy(resp.get("error")) {
                        saw_completed_terminal = true;
                    } else if raw_status == "incomplete" {
                        terminal_fail = Some((
                            "response_incomplete",
                            "upstream response status=incomplete".to_owned(),
                        ));
                    } else if raw_status.is_empty() {
                        terminal_fail = Some((
                            "no_terminal_event",
                            "response.completed missing status=completed".to_owned(),
                        ));
                    } else {
                        terminal_fail = Some((
                            "response_not_completed",
                            format!("upstream response status={raw_status}"),
                        ));
                    }
                }
                continue;
            }
        }
        if ty == "error" || ty == "response.failed" {
            last_err = Some(
                ev.get("error")
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| ev.pointer("/response/error").filter(|v| truthy(Some(v))))
                    .cloned()
                    .unwrap_or_else(|| ev.clone()),
            );
        }
        if truthy(ev.get("model")) {
            model = ev["model"].clone();
        }
    }

    if let Some(e) = last_err {
        return Consumed {
            ok: false,
            status: st,
            headers: reply.headers.clone(),
            body: json!({ "error": e, "id": response_id }),
            text,
            usage,
            stop_reason,
            model,
            vm_id: Value::Null,
        };
    }
    if require_terminal {
        let partial = || Consumed {
            ok: false,
            status: st,
            headers: reply.headers.clone(),
            body: json!({ "id": response_id, "status": stop_reason }),
            text: text.clone(),
            usage: usage.clone(),
            stop_reason: stop_reason.clone(),
            model: model.clone(),
            vm_id: Value::Null,
        };
        if let Some((code, msg)) = terminal_fail {
            return terminal_responses_failure(code, msg, partial());
        }
        if !saw_completed_terminal {
            return terminal_responses_failure(
                "no_terminal_event",
                "Responses stream ended without response.completed".to_owned(),
                partial(),
            );
        }
    }
    let body_status = if truthy(Some(&stop_reason)) {
        stop_reason.clone()
    } else {
        json!("completed")
    };
    Consumed {
        ok: true,
        status: st,
        headers: reply.headers.clone(),
        body: json!({
            "id": response_id,
            "object": "response",
            "model": model,
            "output_text": text,
            "usage": usage,
            "status": body_status,
        }),
        text,
        usage,
        stop_reason,
        model,
        vm_id: Value::Null,
    }
}

fn bare_model_id(model: &str) -> &str {
    let raw = trim(model);
    if raw.is_empty() {
        return "";
    }
    raw.split('/').rfind(|p| !p.is_empty()).unwrap_or(raw)
}

fn gpt_policy_entry<'a>(gpt_policy: Option<&'a Value>, id: &str) -> Option<(&'a str, &'a Value)> {
    let models = gpt_policy?.get("models")?.as_object()?;
    if let Some((k, v)) = models.get_key_value(id) {
        return Some((k.as_str(), v));
    }
    models
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(id))
        .map(|(k, v)| (k.as_str(), v))
}

enum FastAliasResolution {
    Normal,
    Actual,
    Fast {
        base: String,
        service_tier: &'static str,
    },
    Unavailable,
}

fn resolve_gpt_fast_alias(gpt_policy: Option<&Value>, model: &str) -> FastAliasResolution {
    let alias = bare_model_id(model);
    let lower = alias.to_ascii_lowercase();
    if !lower.starts_with("gpt-") || !lower.ends_with("-fast") {
        return FastAliasResolution::Normal;
    }
    if gpt_policy_entry(gpt_policy, alias).is_some() {
        return FastAliasResolution::Actual;
    }
    let base_id = &alias[..alias.len() - 5];
    let Some((base_exact, row)) = gpt_policy_entry(gpt_policy, base_id) else {
        return FastAliasResolution::Unavailable;
    };
    if row.get("enabled") == Some(&Value::Bool(false)) {
        return FastAliasResolution::Unavailable;
    }
    if row.get("expose_fast") != Some(&Value::Bool(true)) {
        return FastAliasResolution::Unavailable;
    }
    let has_priority = row
        .pointer("/catalog/service_tiers")
        .and_then(Value::as_array)
        .is_some_and(|tiers| {
            tiers
                .iter()
                .any(|t| t.get("id").and_then(Value::as_str) == Some("priority"))
        });
    if !has_priority {
        return FastAliasResolution::Unavailable;
    }
    FastAliasResolution::Fast {
        base: base_exact.to_owned(),
        service_tier: "priority",
    }
}

fn is_gpt_model_enabled(gpt_policy: Option<&Value>, id: &str) -> bool {
    if !is_gpt(id) {
        return false;
    }
    let Some(gp) = gpt_policy else {
        return true;
    };
    if let Some((_, row)) = gpt_policy_entry(Some(gp), id) {
        return row.get("enabled") != Some(&Value::Bool(false));
    }
    let is_codex_source = gp.get("source").and_then(Value::as_str) == Some("codex");
    let has_models = gp
        .get("models")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    !(is_codex_source && has_models)
}

fn normalize_codex_reasoning_effort(raw: &str) -> &'static str {
    let effort = trim(raw).to_ascii_lowercase();
    match effort.as_str() {
        "" | "none" | "off" => "",
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" => "xhigh",
        "max" => "max",
        "ultra" => "ultra",
        _ => DEFAULT_CODEX_REASONING_EFFORT,
    }
}

fn normalize_semver3(raw: &str) -> Option<String> {
    let t = trim(raw);
    let s = t
        .strip_prefix('v')
        .or_else(|| t.strip_prefix('V'))
        .unwrap_or(t);
    let parts: Vec<&str> = s.split('.').collect();
    (parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
    .then(|| s.to_owned())
}

fn looks_like_codex_unauthorized(status: u16, headers: &Map<String, Value>, body: &Value) -> bool {
    if status == 401 {
        return true;
    }
    let err = extract_error(status, headers, Some(body), false);
    let blob = format!(
        "{status} {} {} {body}",
        str_or_empty(err.get("code")),
        str_or_empty(err.get("message"))
    )
    .to_ascii_lowercase();
    if blob.contains("unauthorized") {
        return true;
    }
    blob.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "401")
}

fn log_line(log: &mut Vec<Value>, now: i64, level: &str, message: String) {
    log.push(json!({ "at": vm2_slot::util::iso_from_ms(now), "level": level, "message": message }));
}

/// `runVmTestChat(opts)` for both Claude (`/v1/messages`) and Codex/GPT (`/v1/responses`) slots.
pub async fn run_vm_test_chat(i: ChatInputs<'_>, transport: &dyn ChatTransport) -> Value {
    let started = (i.now)();
    let mut log: Vec<Value> = Vec::new();
    let vm_id = trim(i.vm_id).to_owned();
    if vm_id.is_empty() {
        return json!({ "ok": false, "error": { "code": "invalid_request", "message": "vm_id required" }, "log": log, "duration_ms": 0 });
    }
    let api_key = trim(i.api_key).to_owned();
    if api_key.is_empty() {
        return json!({ "ok": false, "error": { "code": "missing_api_key", "message": "gateway master key missing" }, "log": log, "duration_ms": 0 });
    }
    let Some(vm) = i.vm else {
        return json!({ "ok": false, "error": { "code": "vm_not_found", "message": format!("vm not found: {vm_id}") }, "log": log, "duration_ms": 0 });
    };
    let name = vm
        .get("name")
        .filter(|v| truthy(Some(v)))
        .map(|v| string(Some(v)))
        .unwrap_or_else(|| vm_id.clone());
    let now = || (i.now)();
    log_line(&mut log, now(), "info", format!("开始测试账号实例 {name}"));
    log_line(
        &mut log,
        now(),
        "info",
        format!(
            "状态 running={} schedulable={}",
            vm.get("status") == Some(&json!("running")),
            vm.get("schedulable") != Some(&Value::Bool(false))
        ),
    );
    let js_vm = vm2_slot::json_bridge::from_serde(vm);
    let js_routing = vm2_slot::json_bridge::from_serde(i.routing);
    let is_codex = vm2_slot::kind::is_codex_vm(&js_vm);
    // normalizeInferenceEngine: every Claude value resolves to `rust` → cli-hop.
    let engine = if is_codex {
        None
    } else {
        Some("rust".to_owned())
    };
    let cli_hop = !is_codex;
    let dataplane = if is_codex {
        None
    } else {
        Some(
            vm2_slot::engine::resolve_kernel_dataplane(&js_vm, &js_routing)
                .unwrap_or("wrap")
                .to_owned(),
        )
    };
    let crag_v = if dataplane.as_deref() == Some("crag") {
        vm2_slot::engine::resolve_crag_kernel_version(&js_vm, &js_routing)
    } else {
        None
    };
    let route = match (dataplane.as_deref(), crag_v) {
        (Some("crag"), Some("v2")) => "CRAG v2 原生内核",
        (Some("crag"), _) => "CRAG（旧配置已退役）",
        (Some("cc"), _) => "wrap kernel（旧 cc 配置已退役）",
        _ => "cli-node + wrap kernel",
    };
    log_line(
        &mut log,
        now(),
        "info",
        if is_codex {
            "推理 codex-kernel / ChatGPT".to_owned()
        } else if cli_hop {
            format!("推理 {} / {route}", engine.as_deref().unwrap_or("rust"))
        } else {
            format!("推理 {} / http hop", engine.as_deref().unwrap_or("rust"))
        },
    );
    let cred = if is_codex {
        "codex"
    } else {
        credential_mode(vm)
    };
    let has_cred = if is_codex {
        i.codex_has_credential.unwrap_or_else(|| {
            let non_empty = |v: Option<&Value>| {
                v.and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            };
            vm.pointer("/codex/has_access") == Some(&Value::Bool(true))
                || vm.pointer("/codex/has_refresh") == Some(&Value::Bool(true))
                || non_empty(vm.pointer("/codex/access_token"))
                || non_empty(vm.pointer("/codex/refresh_token"))
        })
    } else {
        let c = vm.get("claude");
        vm2_panel::handlers::slots::summary::has_access_presence(c)
            || vm2_panel::handlers::slots::summary::has_refresh_presence(c)
    };
    if !has_cred {
        if is_codex {
            log_line(&mut log, now(), "error", "无 Codex OAuth".into());
            return json!({ "ok": false, "vm_id": vm_id, "error": { "code": "no_credential", "message": "VM has no Codex credential" }, "log": log, "duration_ms": now() - started });
        }
        log_line(
            &mut log,
            now(),
            "error",
            "无 OAuth / Setup Token / Console Key".into(),
        );
        return json!({ "ok": false, "vm_id": vm_id, "error": { "code": "no_credential", "message": "VM has no Claude credential" }, "log": log, "duration_ms": now() - started });
    }
    let layout = if cli_hop {
        Some(vm2_slot::kernel_config::resolve_cli_system_layout(
            &js_vm,
            &js_routing,
            &vm2_slot::env::SlotEnv::from_process(),
        ))
    } else {
        None
    };
    if is_codex {
        log_line(
            &mut log,
            now(),
            "info",
            "凭证 Codex OAuth · OpenAI Responses 入站".into(),
        );
    } else {
        let suffix = if dataplane.as_deref() == Some("crag") {
            format!(" · {route}")
        } else if cli_hop {
            if layout == Some("zero") {
                " · cli-hop · 零注入模式".into()
            } else {
                " · cli-hop · CLI 官方提示词".into()
            }
        } else {
            " · 网关统一提示词入站".into()
        };
        log_line(&mut log, now(), "info", format!("凭证 {cred}{suffix}"));
    }
    if !truthy(path(Some(vm), &["proxy", "url"])) && !truthy(path(Some(vm), &["proxy", "host"])) {
        log_line(
            &mut log,
            now(),
            "error",
            "当前实例未绑定 SOCKS5 代理，已拒绝测试，请先绑定代理后再试。".into(),
        );
        return json!({ "ok": false, "vm_id": vm_id, "error": { "code": "proxy_required", "message": "slot SOCKS5 is required for test-chat" }, "log": log, "duration_ms": now() - started });
    }
    let host = path(Some(vm), &["proxy", "host"])
        .filter(|v| truthy(Some(v)))
        .map(|v| string(Some(v)))
        .unwrap_or_else(|| "bound".into());
    log_line(&mut log, now(), "info", format!("代理 {host}"));
    let mut model = trim(i.model).to_owned();
    let mut service_tier: Option<&'static str> = None;
    if model.is_empty() {
        model = i
            .default_model
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                if is_codex {
                    i.gpt_policy.and_then(default_gpt_test_model)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                if is_codex {
                    "gpt-5.4".to_owned()
                } else {
                    "claude-haiku-4-5-20251001".to_owned()
                }
            });
    }
    log_line(&mut log, now(), "info", format!("模型 {model}"));
    if is_codex {
        match resolve_gpt_fast_alias(i.gpt_policy, &model) {
            FastAliasResolution::Unavailable => {
                log_line(&mut log, now(), "error", format!("模型不可用: {model}"));
                return json!({
                    "ok": false,
                    "vm_id": vm_id,
                    "model": model,
                    "error": { "code": "model_fast_unavailable", "message": "Fast alias is unavailable" },
                    "log": log,
                    "duration_ms": now() - started
                });
            }
            FastAliasResolution::Fast {
                base,
                service_tier: tier,
            } => {
                model = base;
                service_tier = Some(tier);
            }
            FastAliasResolution::Normal | FastAliasResolution::Actual => {}
        }
        if !is_gpt(&model)
            || (!i.skip_model_policy_check && !is_gpt_model_enabled(i.gpt_policy, &model))
        {
            log_line(&mut log, now(), "error", format!("模型不可用: {model}"));
            return json!({
                "ok": false,
                "vm_id": vm_id,
                "model": model,
                "error": { "code": "model_not_allowed", "message": "GPT slot only accepts GPT models" },
                "log": log,
                "duration_ms": now() - started
            });
        }
    } else {
        let ids = vm2_sched_helpers::dataplane::catalog::filter_public_model_ids(i.policy, &[]);
        if let Err(e) = validate_official_model(i.policy, &model, &ids) {
            log_line(
                &mut log,
                now(),
                "error",
                format!("模型不可用: {}", str_or_empty(e.get("message"))),
            );
            return json!({ "ok": false, "vm_id": vm_id, "model": model, "error": e, "log": log, "duration_ms": now() - started });
        }
        if i.policy.entry(&model).get("enabled") == Some(&Value::Bool(false)) {
            log_line(&mut log, now(), "error", "模型在策略中已禁用".into());
            return json!({ "ok": false, "vm_id": vm_id, "model": model, "error": { "code": "model_disabled", "message": "model disabled by policy" }, "log": log, "duration_ms": now() - started });
        }
        if is_gpt(&model) {
            let message = "Claude slot only accepts Claude models";
            log_line(&mut log, now(), "error", message.into());
            return json!({ "ok": false, "vm_id": vm_id, "model": model, "error": { "code": "model_not_allowed", "message": message }, "log": log, "duration_ms": now() - started });
        }
    }
    let prompt = {
        let p = trim(if i.prompt.is_empty() {
            DEFAULT_PROMPT
        } else {
            i.prompt
        })
        .to_owned();
        if p.is_empty() {
            DEFAULT_PROMPT.to_owned()
        } else {
            p
        }
    };
    let entry = if is_codex {
        gpt_policy_entry(i.gpt_policy, &model)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| json!({}))
    } else {
        i.policy.entry(&model)
    };
    let params = entry.get("params").cloned().unwrap_or(json!({}));
    let caps = entry.get("capabilities").cloned().unwrap_or(json!({}));
    let effort = if is_codex {
        let raw_effort = i
            .reasoning_effort
            .filter(|s| !trim(s).is_empty())
            .unwrap_or(DEFAULT_CODEX_REASONING_EFFORT);
        normalize_codex_reasoning_effort(raw_effort)
    } else {
        ""
    };
    let mut max_tokens = number(i.max_tokens);
    if !max_tokens.is_finite() || max_tokens <= 0.0 {
        let d = number(params.get("max_tokens_default"));
        max_tokens = if d.is_finite() && d != 0.0 {
            d
        } else {
            DEFAULT_MAX_TOKENS
        };
    }
    let cap = {
        let c = number(params.get("max_tokens_cap"));
        if c.is_finite() && c != 0.0 {
            c
        } else {
            128_000.0
        }
    };
    let max_tokens = max_tokens.floor().max(1.0).min(cap);
    let adaptive = !is_codex
        && (caps.get("requires_adaptive") == Some(&Value::Bool(true))
            || caps.get("thinking_mode") == Some(&json!("adaptive_only")));
    let prompt_json_prefix = vm2_core::jscompat_local::utf16_prefix(
        &serde_json::to_string(&prompt).unwrap_or_default(),
        120,
    )
    .to_owned();
    log_line(
        &mut log,
        now(),
        "info",
        if is_codex {
            format!(
                "prompt={prompt_json_prefix} effort={}",
                if effort.is_empty() { "none" } else { effort }
            )
        } else {
            format!(
                "prompt={prompt_json_prefix} max_tokens={} thinking={}",
                crate::js::num_to_string(max_tokens),
                if caps.get("requires_adaptive") == Some(&Value::Bool(true)) {
                    "adaptive"
                } else {
                    "off"
                }
            )
        },
    );
    let (inbound, inbound_ua, identity_source, v1_path, mut headers) = if is_codex {
        let catalog_ver = match i.codex_catalog_version {
            Some(Ok(v)) => v.to_owned(),
            Some(Err(code)) => {
                let message = "无法获取 Codex catalog client 版本";
                log_line(&mut log, now(), "error", message.into());
                return json!({
                    "ok": false,
                    "vm_id": vm_id,
                    "model": model,
                    "error": { "code": code, "message": message },
                    "log": log,
                    "duration_ms": now() - started
                });
            }
            None => {
                let configured = i
                    .routing
                    .pointer("/codex/catalog_client_version")
                    .and_then(Value::as_str)
                    .map(trim)
                    .unwrap_or("");
                if !configured.is_empty() && !configured.eq_ignore_ascii_case("auto") {
                    match normalize_semver3(configured) {
                        Some(v) => v,
                        None => {
                            let message = "无法获取 Codex catalog client 版本";
                            log_line(&mut log, now(), "error", message.into());
                            return json!({
                                "ok": false,
                                "vm_id": vm_id,
                                "model": model,
                                "error": { "code": "invalid_catalog_version", "message": message },
                                "log": log,
                                "duration_ms": now() - started
                            });
                        }
                    }
                } else {
                    CODEX_CATALOG_DEFAULT_VERSION.to_owned()
                }
            }
        };
        let mut content_blocks = vec![json!({ "type": "input_text", "text": prompt })];
        if let Some(extra) = i.extra_input_content {
            content_blocks.extend(extra.iter().cloned());
        }
        let mut body = json!({
            "model": model,
            "input": [{
                "type": "message",
                "role": "user",
                "content": content_blocks,
            }],
            "stream": true,
            "store": false,
        });
        if !effort.is_empty() {
            body["reasoning"] = json!({ "effort": effort });
        }
        if let Some(tier) = service_tier {
            body["service_tier"] = json!(tier);
        }
        let ua = format!("{CODEX_CATALOG_ORIGINATOR}/{catalog_ver} (linux x86_64)");
        let install_id = vm
            .get("device_id")
            .filter(|v| truthy(Some(v)))
            .map(|v| string(Some(v)))
            .unwrap_or_else(|| vm_id.clone());
        let hdrs: Vec<(String, String)> = vec![
            ("content-type".into(), "application/json".into()),
            ("authorization".into(), format!("Bearer {api_key}")),
            ("x-api-key".into(), api_key.clone()),
            ("x-kin-vm".into(), vm_id.clone()),
            ("x-session-id".into(), String::new()),
            ("user-agent".into(), ua.clone()),
            ("x-codex-installation-id".into(), install_id),
            ("session-id".into(), format!("kin-test-{vm_id}")),
            ("accept".into(), "text/event-stream".into()),
        ];
        (body, ua, "codex", "/v1/responses", hdrs)
    } else {
        let body = json!({
            "model": model,
            "max_tokens": crate::js::num(max_tokens),
            "stream": true,
            "temperature": 1,
            "thinking": { "type": if adaptive { "adaptive" } else { "disabled" } },
            "messages": [{ "role": "user", "content": prompt }],
        });
        let hdrs: Vec<(String, String)> = vec![
            ("content-type".into(), "application/json".into()),
            ("authorization".into(), format!("Bearer {api_key}")),
            ("x-api-key".into(), api_key.clone()),
            ("x-kin-vm".into(), vm_id.clone()),
            ("x-session-id".into(), String::new()),
            ("user-agent".into(), TEST_USER_AGENT.into()),
            ("anthropic-version".into(), "2023-06-01".into()),
            ("accept".into(), "text/event-stream".into()),
        ];
        (
            body,
            TEST_USER_AGENT.to_owned(),
            "slot",
            "/v1/messages",
            hdrs,
        )
    };
    log_line(
        &mut log,
        now(),
        "info",
        format!("入站 ua={inbound_ua} beta=(none) identity={identity_source}"),
    );
    log_line(
        &mut log,
        now(),
        "info",
        format!("入站请求 POST {v1_path}（定向实例 {vm_id}，经网关标准用户路径）"),
    );
    let t = number(i.timeout_ms);
    let timeout_ms = (if t.is_finite() && t != 0.0 {
        t
    } else {
        90_000.0
    })
    .clamp(10_000.0, 600_000.0) as u64;
    for (k, v) in i.extra_headers {
        let k = k.to_lowercase();
        headers.retain(|(h, _)| *h != k);
        headers.push((k, (*v).to_owned()));
    }
    let req = ChatRequest {
        path: v1_path,
        headers,
        body: inbound.clone(),
        timeout_ms,
    };
    let final_only = is_codex
        && i.require_codex_terminal
        && i.extra_headers.iter().any(|(k, v)| {
            *k == "x-session-id" && v.starts_with(crate::openai_degraded::PROBE_SESSION_PREFIX)
        });
    let consumed = match transport.send(&req).await {
        Ok(reply) => {
            if is_codex {
                consume_responses(&reply, i.require_codex_terminal, final_only)
            } else {
                consume(&reply)
            }
        }
        Err(e) => Consumed {
            ok: false,
            status: 0,
            headers: Map::new(),
            body: json!({ "error": {
                "type": if e.aborted { "cancelled" } else { "worker_error" },
                "code": if e.aborted { "aborted".to_owned() } else if e.code.is_empty() { "fetch_error".to_owned() } else { e.code.clone() },
                "message": if e.aborted { format!("loopback {v1_path} timed out") } else { vm2_core::jscompat_local::utf16_prefix(&e.message, 300).to_owned() },
            } }),
            text: String::new(),
            usage: Value::Null,
            stop_reason: Value::Null,
            model: Value::Null,
            vm_id: Value::Null,
        },
    };
    let duration = now() - started;
    let text = if final_only || !consumed.text.is_empty() {
        consumed.text.clone()
    } else {
        extract_text(Some(&consumed.body))
    };
    let usage = if truthy(Some(&consumed.usage)) {
        consumed.usage.clone()
    } else {
        consumed
            .body
            .get("usage")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut err = if consumed.ok {
        Value::Null
    } else {
        extract_error(
            consumed.status,
            &consumed.headers,
            Some(&consumed.body),
            !is_codex,
        )
    };
    if !consumed.ok
        && consumed.status == 401
        && (cred == "setup-token" || cred == "official-setup-token")
    {
        let m = str_or_empty(err.get("message"));
        err["code"] = json!("setup_token_invalid");
        err["message"] = json!(format!(
            "{m}。Setup Token 已按兼容认证方式发送；上游仍返回 401 表示凭证已失效，请重新运行官方 claude setup-token 并导入。"
        ));
    } else if !consumed.ok && consumed.status == 401 && cred == "apikey" {
        let m = str_or_empty(err.get("message"));
        err["code"] = json!("apikey_invalid");
        err["message"] = json!(format!(
            "{m}。已按 Console API Key 方式校验；上游仍返回 401 表示密钥无效或已停用。"
        ));
    } else if !consumed.ok
        && cred == "codex"
        && looks_like_codex_unauthorized(consumed.status, &consumed.headers, &consumed.body)
    {
        err["code"] = json!("oauth_unauthorized");
    }
    let stop = if truthy(Some(&consumed.stop_reason)) {
        consumed.stop_reason.clone()
    } else {
        consumed
            .body
            .get("stop_reason")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    if consumed.ok {
        log_line(
            &mut log,
            now(),
            "ok",
            format!(
                "成功 status={} stop={} {duration}ms",
                consumed.status,
                if truthy(Some(&stop)) {
                    string(Some(&stop))
                } else {
                    "—".into()
                }
            ),
        );
        if truthy(Some(&consumed.vm_id)) {
            log_line(
                &mut log,
                now(),
                "info",
                format!("命中实例 {}", string(Some(&consumed.vm_id))),
            );
        }
        if !text.is_empty() {
            log_line(
                &mut log,
                now(),
                "content",
                vm2_core::jscompat_local::utf16_prefix(&text, 2000).to_owned(),
            );
        }
        if truthy(Some(&usage)) {
            let g = |k: &str| {
                usage
                    .get(k)
                    .filter(|v| present(Some(v)))
                    .map(|v| string(Some(v)))
            };
            log_line(
                &mut log,
                now(),
                "info",
                format!(
                    "usage in={} out={} cache_read={}",
                    g("input_tokens").unwrap_or_else(|| "—".into()),
                    g("output_tokens").unwrap_or_else(|| "—".into()),
                    g("cache_read_input_tokens").unwrap_or_else(|| "0".into())
                ),
            );
        }
    } else {
        log_line(
            &mut log,
            now(),
            "error",
            format!(
                "失败 status={}: {}",
                consumed.status,
                str_or_empty(err.get("message"))
            ),
        );
        if truthy(err.get("request_id")) {
            log_line(
                &mut log,
                now(),
                "info",
                format!("request_id={}", string(err.get("request_id"))),
            );
        }
    }
    let account = [
        path(Some(vm), &["claude", "account_uuid"]),
        vm.get("account_uuid"),
    ]
    .iter()
    .copied()
    .find(|v| truthy(*v))
    .flatten()
    .cloned()
    .unwrap_or(Value::Null);
    let inbound_class = if is_codex {
        "openai_responses"
    } else if cli_hop {
        "cli_hop_passthrough"
    } else if cred == "apikey" {
        "unofficial_apikey"
    } else if cred == "setup-token" || cred == "official-setup-token" {
        "unofficial_setup_token"
    } else {
        "unofficial_oauth"
    };
    json!({
        "ok": consumed.ok,
        "vm_id": vm_id,
        "vm_name": vm.get("name").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
        "account_uuid": account,
        "model": model,
        "prompt": prompt,
        "max_tokens": crate::js::num(max_tokens),
        "status": consumed.status,
        "stop_reason": stop,
        "usage": usage,
        "text": if text.is_empty() { Value::Null } else if final_only { json!(text) } else { json!(vm2_core::jscompat_local::utf16_prefix(&text, i.max_text_chars.unwrap_or(4000))) },
        "body": if consumed.ok { consumed.body.clone() } else { Value::Null },
        "error": if consumed.ok { Value::Null } else { err },
        "duration_ms": duration,
        "via": "v1-loopback",
        "credential_mode": cred,
        "inference_engine": engine,
        "dataplane": dataplane,
        "official_cc_inference": if cli_hop { json!("cli-hop") } else { Value::Null },
        "debug": {
            "path": v1_path,
            "pin_vm": vm_id,
            "inbound_ua": inbound_ua,
            "inbound_beta": null,
            "inbound_class": inbound_class,
            "rewritten": false,
            "thinking": if is_codex { Value::Null } else { inbound["thinking"]["type"].clone() },
            "hit_vm": consumed.vm_id,
            "upstream_model": if truthy(Some(&consumed.model)) { consumed.model.clone() } else { consumed.body.get("model").cloned().unwrap_or(Value::Null) },
            "inference_engine": engine,
            "dataplane": dataplane,
            "official_cc_inference": if cli_hop { json!("cli-hop") } else { Value::Null },
        },
        "log": log,
    })
}

/// `listTestableModels('anthropic')[0]?.id` (vm-test-chat.mjs:106): the public catalog (else the
/// enabled policy models), GPT ids dropped, haiku < sonnet < opus < other, then `localeCompare`.
pub fn default_test_model(policy: &ModelPolicy) -> Option<String> {
    let mut ids: Vec<String> =
        vm2_sched_helpers::dataplane::catalog::list_official_models(policy, &[], "model-policy")
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
    if ids.is_empty() {
        ids = policy
            .doc()
            .get("models")
            .and_then(Value::as_object)
            .map(|ms| {
                ms.iter()
                    .filter(|(_, c)| c.get("enabled") != Some(&Value::Bool(false)))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
    }
    let rank = |id: &str| {
        let s = id.to_lowercase();
        if s.contains("haiku") {
            0
        } else if s.contains("sonnet") {
            1
        } else if s.contains("opus") {
            2
        } else {
            3
        }
    };
    let mut ids: Vec<String> = ids.into_iter().filter(|id| !is_gpt(id)).collect();
    ids.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| crate::js::locale_cmp(a, b))
    });
    ids.into_iter().next()
}

fn gpt_rank(id: &str) -> i64 {
    let s = id.to_ascii_lowercase();
    let mini = if s.contains("mini") || s.contains("nano") {
        1_i64
    } else {
        0_i64
    };
    let parse_ver = |prefix: &str| -> Option<(i64, i64)> {
        let pos = s.find(prefix)?;
        let rest = &s[pos + prefix.len()..];
        let mut digits = rest.split(|c: char| !c.is_ascii_digit());
        let maj_str = digits.next().filter(|p| !p.is_empty())?;
        let major: i64 = maj_str.parse().ok()?;
        let after_maj = &rest[maj_str.len()..];
        let minor = if let Some(dot_rest) = after_maj.strip_prefix('.') {
            let min_str: String = dot_rest.chars().take_while(char::is_ascii_digit).collect();
            min_str.parse::<i64>().unwrap_or(0)
        } else {
            0
        };
        Some((major, minor))
    };
    let (major, minor) = parse_ver("gpt-")
        .or_else(|| parse_ver("codex-"))
        .unwrap_or((0, 0));
    mini * 1000 - major * 10 - minor
}

/// `listTestableModels('openai')[0]?.id` (`vm-test-chat.mjs:99-128`): enabled GPT models in
/// `gpt_model_policy`, sorted by `gptRank(id)` then `localeCompare`.
pub fn default_gpt_test_model(gpt_policy: &Value) -> Option<String> {
    let models = gpt_policy.get("models").and_then(Value::as_object)?;
    let mut ids: Vec<String> = models
        .iter()
        .filter(|(id, row)| is_gpt(id) && row.get("enabled") != Some(&Value::Bool(false)))
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort_by(|a, b| {
        gpt_rank(a)
            .cmp(&gpt_rank(b))
            .then_with(|| crate::js::locale_cmp(a, b))
    });
    ids.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeTransport {
        seen: Mutex<Vec<ChatRequest>>,
        reply: Result<ChatReply, TransportError>,
    }

    impl ChatTransport for FakeTransport {
        fn send<'a>(
            &'a self,
            req: &'a ChatRequest,
        ) -> BoxFut<'a, Result<ChatReply, TransportError>> {
            let reply = self.reply.clone();
            self.seen.lock().unwrap().push(req.clone());
            Box::pin(async move { reply })
        }
    }

    fn gpt_policy_doc() -> Value {
        json!({
            "source": "codex",
            "models": {
                "gpt-5.4": {
                    "id": "gpt-5.4",
                    "enabled": true,
                    "expose_fast": true,
                    "params": { "max_tokens_default": 16384, "max_tokens_cap": 128000 },
                    "catalog": { "service_tiers": [{ "id": "priority" }] }
                },
                "gpt-5.4-mini": {
                    "id": "gpt-5.4-mini",
                    "enabled": true,
                    "expose_fast": false,
                    "params": { "max_tokens_default": 16384, "max_tokens_cap": 128000 }
                },
                "gpt-5.3-codex": {
                    "id": "gpt-5.3-codex",
                    "enabled": false
                }
            }
        })
    }

    fn codex_vm(with_cred: bool) -> Value {
        json!({
            "id": "vm-cx1",
            "name": "codex-01",
            "status": "running",
            "schedulable": true,
            "codex_kernel": true,
            "device_id": "dev-cx-1",
            "claude": { "refresh_error": "credential_required" },
            "codex": { "has_access": with_cred, "has_refresh": false },
            "proxy": { "id": "px1", "host": "127.0.0.1", "port": 1080 }
        })
    }

    #[tokio::test]
    async fn codex_test_chat_rejects_missing_credential_without_claude_error() {
        let vm = codex_vm(false);
        let policy = ModelPolicy::new(json!({ "models": {} }));
        let gpt = gpt_policy_doc();
        let routing = json!({});
        let transport = FakeTransport {
            seen: Mutex::new(Vec::new()),
            reply: Ok(ChatReply {
                status: 200,
                headers: Map::new(),
                content_type: "application/json".into(),
                body: b"{}".to_vec(),
            }),
        };
        let now = || 1_700_000_000_000_i64;
        let out = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "",
                prompt: "ping",
                max_tokens: None,
                reasoning_effort: None,
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: Some(false),
                codex_catalog_version: None,
                require_codex_terminal: false,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &transport,
        )
        .await;
        assert_eq!(out["ok"], false);
        assert_eq!(out["error"]["code"], "no_credential");
        assert_eq!(out["error"]["message"], "VM has no Codex credential");
        assert!(transport.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn codex_test_chat_sends_responses_payload_and_parses_sse() {
        let vm = codex_vm(true);
        let policy = ModelPolicy::new(json!({ "models": {} }));
        let gpt = gpt_policy_doc();
        let routing = json!({});
        let sse = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Codex!\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n",
        );
        let transport = FakeTransport {
            seen: Mutex::new(Vec::new()),
            reply: Ok(ChatReply {
                status: 200,
                headers: Map::new(),
                content_type: "text/event-stream".into(),
                body: sse.as_bytes().to_vec(),
            }),
        };
        let now = || 1_700_000_000_000_i64;
        let out = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "",
                prompt: "hello",
                max_tokens: None,
                reasoning_effort: None,
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: Some(true),
                codex_catalog_version: Some(Ok("0.181.2")),
                require_codex_terminal: true,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &transport,
        )
        .await;
        assert_eq!(out["ok"], true, "unexpected failure: {out}");
        assert_eq!(out["model"], "gpt-5.4");
        assert_eq!(out["text"], "Hello Codex!");
        assert_eq!(out["status"], 200);
        assert_eq!(out["stop_reason"], "completed");
        assert_eq!(out["credential_mode"], "codex");
        assert_eq!(out["inference_engine"], Value::Null);
        assert_eq!(out["dataplane"], Value::Null);
        assert_eq!(out["official_cc_inference"], Value::Null);
        assert_eq!(out["debug"]["path"], "/v1/responses");
        assert_eq!(out["debug"]["inbound_class"], "openai_responses");
        assert_eq!(
            out["debug"]["inbound_ua"],
            "codex_cli_rs/0.181.2 (linux x86_64)"
        );

        let sent = transport.seen.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let req = &sent[0];
        assert_eq!(req.path, "/v1/responses");
        assert_eq!(req.body["model"], "gpt-5.4");
        assert_eq!(req.body["stream"], true);
        assert_eq!(req.body["store"], false);
        assert_eq!(req.body["reasoning"]["effort"], "medium");
        assert_eq!(
            req.body["input"],
            json!([{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hello" }] }])
        );
        assert!(!req.headers.iter().any(|(k, _)| k == "anthropic-version"));
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "x-codex-installation-id" && v == "dev-cx-1")
        );
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "session-id" && v == "kin-test-vm-cx1")
        );
    }

    #[tokio::test]
    async fn codex_test_chat_handles_fast_alias_policy_rejection_and_incomplete_terminal() {
        let vm = codex_vm(true);
        let policy = ModelPolicy::new(json!({ "models": {} }));
        let gpt = gpt_policy_doc();
        let routing = json!({});
        let now = || 1_700_000_000_000_i64;

        // 1. Valid -fast alias sets service_tier=priority and resolves base model
        let transport = FakeTransport {
            seen: Mutex::new(Vec::new()),
            reply: Ok(ChatReply {
                status: 200,
                headers: Map::new(),
                content_type: "application/json".into(),
                body: serde_json::to_vec(&json!({
                    "id": "resp_json",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [{ "content": [{ "type": "output_text", "text": "fast ok" }] }],
                }))
                .unwrap(),
            }),
        };
        let fast_out = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "gpt-5.4-fast",
                prompt: "hi",
                max_tokens: None,
                reasoning_effort: Some("high"),
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: Some(true),
                codex_catalog_version: None,
                require_codex_terminal: true,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &transport,
        )
        .await;
        assert_eq!(fast_out["ok"], true);
        assert_eq!(fast_out["model"], "gpt-5.4");
        assert_eq!(fast_out["text"], "fast ok");
        {
            let sent = transport.seen.lock().unwrap();
            assert_eq!(sent[0].body["service_tier"], "priority");
            assert_eq!(sent[0].body["reasoning"]["effort"], "high");
        }

        // 2. Disabled model or Claude model is refused by GPT policy
        let disabled_out = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "gpt-5.3-codex",
                prompt: "hi",
                max_tokens: None,
                reasoning_effort: None,
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: Some(true),
                codex_catalog_version: None,
                require_codex_terminal: false,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &transport,
        )
        .await;
        assert_eq!(disabled_out["ok"], false);
        assert_eq!(disabled_out["error"]["code"], "model_not_allowed");

        // 3. require_codex_terminal rejects SSE stream without response.completed
        let no_term = FakeTransport {
            seen: Mutex::new(Vec::new()),
            reply: Ok(ChatReply {
                status: 200,
                headers: Map::new(),
                content_type: "text/event-stream".into(),
                body: b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n"
                    .to_vec(),
            }),
        };
        let inc_out = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "gpt-5.4",
                prompt: "hi",
                max_tokens: None,
                reasoning_effort: Some("none"),
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: Some(true),
                codex_catalog_version: None,
                require_codex_terminal: true,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &no_term,
        )
        .await;
        assert_eq!(inc_out["ok"], false);
        assert_eq!(inc_out["error"]["code"], "no_terminal_event");
        assert!(
            no_term.seen.lock().unwrap()[0]
                .body
                .get("reasoning")
                .is_none()
        );
    }

    #[tokio::test]
    async fn codex_test_chat_default_model_unauthorized_and_unavailable_fast_alias() {
        let gpt = json!({
            "source": "codex",
            "models": {
                "gpt-5.4-mini": { "id": "gpt-5.4-mini", "enabled": true, "expose_fast": false },
                "gpt-5.4": { "id": "gpt-5.4", "enabled": true },
                "gpt-6.0": { "id": "gpt-6.0", "enabled": false }
            }
        });
        assert_eq!(default_gpt_test_model(&gpt).as_deref(), Some("gpt-5.4"));

        let vm = codex_vm(true);
        let policy = ModelPolicy::new(json!({ "models": {} }));
        let routing = json!({});
        let now = || 1_700_000_000_000_i64;
        let transport_401 = FakeTransport {
            seen: Mutex::new(Vec::new()),
            reply: Ok(ChatReply {
                status: 401,
                headers: Map::new(),
                content_type: "application/json".into(),
                body: serde_json::to_vec(&json!({ "error": { "message": "Unauthorized" } }))
                    .unwrap(),
            }),
        };

        // 1. Unavailable fast alias
        let fast_unavail = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "gpt-5.4-mini-fast",
                prompt: "hi",
                max_tokens: None,
                reasoning_effort: None,
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: None,
                codex_catalog_version: None,
                require_codex_terminal: false,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &transport_401,
        )
        .await;
        assert_eq!(fast_unavail["ok"], false);
        assert_eq!(fast_unavail["error"]["code"], "model_fast_unavailable");

        // 2. Claude model on Codex slot rejected before transport
        let claude_model = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "claude-haiku-4-5-20251001",
                prompt: "hi",
                max_tokens: None,
                reasoning_effort: None,
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: None,
                codex_catalog_version: None,
                require_codex_terminal: false,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &transport_401,
        )
        .await;
        assert_eq!(claude_model["ok"], false);
        assert_eq!(claude_model["error"]["code"], "model_not_allowed");
        assert!(transport_401.seen.lock().unwrap().is_empty());

        // 3. 401 maps to oauth_unauthorized
        let unauth = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "",
                prompt: "hi",
                max_tokens: None,
                reasoning_effort: None,
                timeout_ms: None,
                extra_headers: &[],
                now: &now,
                default_model: None,
                codex_has_credential: None,
                codex_catalog_version: None,
                require_codex_terminal: false,
                extra_input_content: None,
                skip_model_policy_check: false,
                max_text_chars: None,
            },
            &transport_401,
        )
        .await;
        assert_eq!(unauth["ok"], false);
        assert_eq!(unauth["error"]["code"], "oauth_unauthorized");
    }

    #[test]
    fn question_probe_excludes_reasoning_commentary_and_unfinished_output() {
        let mut reply = ChatReply {
            status: 200,
            headers: Map::new(),
            content_type: "text/event-stream".into(),
            body: b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"21\"}\n\n".to_vec(),
        };
        assert!(!consume_responses(&reply, true, true).ok);
        reply.body.extend_from_slice(
            b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        );
        assert_eq!(consume_responses(&reply, true, true).text, "21");
        reply.content_type = "application/json".into();
        reply.body = json!({"status":"completed", "output_text":"21", "output":[
            {"type":"reasoning", "content":[{"type":"output_text", "text":"21"}]},
            {"type":"message", "phase":"commentary", "content":[{"type":"output_text", "text":"21"}]}
        ]}).to_string().into_bytes();
        assert!(consume_responses(&reply, true, true).text.is_empty());
    }

    #[tokio::test]
    async fn question_probe_only_grades_completed_final_assistant_text() {
        let vm = codex_vm(true);
        let policy = ModelPolicy::new(json!({ "models": {} }));
        let gpt = gpt_policy_doc();
        let sid = "audio-probe-question-vm-cx1-uuid";
        let transport = FakeTransport {
            seen: Mutex::new(Vec::new()),
            reply: Ok(ChatReply {
                status: 200,
                headers: Map::new(),
                content_type: "text/event-stream".into(),
                body: concat!(
                    "data: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"21\"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"21\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
                    "{\"type\":\"reasoning\",\"content\":[{\"type\":\"output_text\",\"text\":\"21\"}]},",
                    "{\"type\":\"message\",\"role\":\"assistant\",\"phase\":\"final_answer\",\"content\":[{\"type\":\"output_text\",\"text\":\"22\"}]}]}}\n\n"
                ).as_bytes().to_vec(),
            }),
        };
        let out = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &json!({}),
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "test",
                model: "gpt-6.3-astra",
                prompt: "一道题",
                max_tokens: None,
                reasoning_effort: Some("low"),
                timeout_ms: Some(&json!(31000)),
                extra_headers: &[("x-session-id", sid), ("session-id", sid)],
                now: &|| 1_700_000_000_000,
                default_model: None,
                codex_has_credential: Some(true),
                codex_catalog_version: None,
                require_codex_terminal: true,
                extra_input_content: None,
                skip_model_policy_check: true,
                max_text_chars: None,
            },
            &transport,
        )
        .await;
        assert_eq!(out["ok"], true);
        assert_eq!(out["text"], "22");
        let seen = transport.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let req = &seen[0];
        assert_eq!(
            req.body["input"][0]["content"],
            json!([{"type":"input_text","text":"一道题"}])
        );
        assert_eq!(req.body["model"], "gpt-6.3-astra");
        assert_eq!(req.timeout_ms, 31000);
        for (k, v) in [
            ("x-kin-vm", "vm-cx1"),
            ("x-session-id", sid),
            ("session-id", sid),
        ] {
            assert!(
                req.headers
                    .iter()
                    .any(|(key, value)| key == k && value == v)
            );
        }
    }

    #[tokio::test]
    async fn codex_test_chat_audio_probe_skips_policy_appends_content_and_overrides_session_headers()
     {
        let vm = codex_vm(true);
        let policy = ModelPolicy::new(json!({ "models": {} }));
        let gpt = gpt_policy_doc(); // does not include gpt-6.3-astra
        let routing = json!({});
        let now = || 1_700_000_000_000_i64;
        let transport = FakeTransport {
            seen: Mutex::new(Vec::new()),
            reply: Ok(ChatReply {
                status: 200,
                headers: Map::new(),
                content_type: "text/event-stream".into(),
                body: concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_audio\",\"model\":\"gpt-6.3-astra\",\"status\":\"completed\"}}\n\n"
                )
                .as_bytes()
                .to_vec(),
            }),
        };

        let sid = "audio-probe-vm-cx1-test-uuid";
        let audio_blocks =
            vec![json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="})];
        let headers = [("x-session-id", sid), ("session-id", sid)];
        let timeout_val = json!(45_000);

        let out = run_vm_test_chat(
            ChatInputs {
                vm: Some(&vm),
                vm_id: "vm-cx1",
                routing: &routing,
                policy: &policy,
                gpt_policy: Some(&gpt),
                api_key: "sk-master",
                model: "gpt-6.3-astra",
                prompt: "Reply OK",
                max_tokens: None,
                reasoning_effort: Some("low"),
                timeout_ms: Some(&timeout_val),
                extra_headers: &headers,
                now: &now,
                default_model: None,
                codex_has_credential: Some(true),
                codex_catalog_version: None,
                require_codex_terminal: true,
                extra_input_content: Some(&audio_blocks),
                skip_model_policy_check: true,
                max_text_chars: None,
            },
            &transport,
        )
        .await;

        assert_eq!(out["ok"], true);
        assert_eq!(out["status"], 200);
        assert_eq!(out["model"], "gpt-6.3-astra");
        assert_eq!(out["text"], "OK");

        let sent = transport.seen.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let req = &sent[0];
        assert_eq!(req.path, "/v1/responses");
        assert_eq!(req.body["model"], "gpt-6.3-astra");
        assert_eq!(req.body["stream"], true);
        assert_eq!(req.body["reasoning"]["effort"], "low");

        let content = req.body["input"][0]["content"]
            .as_array()
            .expect("user message content array");
        assert_eq!(content.len(), 2);
        assert_eq!(
            content[0],
            json!({ "type": "input_text", "text": "Reply OK" })
        );
        assert_eq!(content[1]["type"], "input_audio");
        assert!(
            content[1]["audio_url"]
                .as_str()
                .unwrap_or("")
                .starts_with("data:audio/wav;base64,")
        );

        let x_sids: Vec<&str> = req
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-session-id"))
            .map(|(_, v)| v.as_str())
            .collect();
        let sids: Vec<&str> = req
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("session-id"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(x_sids, vec![sid]);
        assert_eq!(sids, vec![sid]);
    }
}
