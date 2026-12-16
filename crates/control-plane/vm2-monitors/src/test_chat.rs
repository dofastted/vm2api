//! `runVmTestChat` (admin/vm-test-chat.mjs:1107), the Claude path: the per-slot request the test
//! schedule (`runTest`) and the health probe (`runChat`, with `x-kin-health-real: 1`) send.
//!
//! It validates the slot (credential, bound proxy, model), builds the plain gateway inbound
//! (`POST /v1/messages`, master key, `x-kin-vm: <id>`, `kin-console-test/1.0`, stream, thinking off
//! unless the model is adaptive-only), sends it through [`ChatTransport`] (vm2d: the in-process data
//! plane entry; Node: a loopback HTTP request) and turns the reply into Node's result object
//! (`consumeMessagesResponse` + `extractError`). Codex slots are refused like any non-Claude model
//! (the platform is gone; DIFFERENCES S9c-03).

use serde_json::{Map, Value, json};
use vm2_sched_helpers::dataplane::model_policy::ModelPolicy;
use vm2_slotjobs::world::BoxFut;

use crate::js::{number, path, present, string, trim, truthy};

const DEFAULT_PROMPT: &str = "hello";
const DEFAULT_MAX_TOKENS: f64 = 64.0;
pub const TEST_USER_AGENT: &str = "kin-console-test/1.0";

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
    pub api_key: &'a str,
    pub model: &'a str,
    pub prompt: &'a str,
    pub max_tokens: Option<&'a Value>,
    pub timeout_ms: Option<&'a Value>,
    pub extra_headers: &'a [(&'a str, &'a str)],
    pub now: &'a (dyn Fn() -> i64 + Send + Sync),
    /// `listTestableModels('anthropic')[0]?.id` when no model was given.
    pub default_model: Option<&'a str>,
}

fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { string(v) } else { String::new() }
}

/// `credentialModeOfVm` / `testChatCredentialMode` (Claude).
pub fn credential_mode(vm: &Value) -> &'static str {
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

/// `extractError(result, { wrapHop: true })`.
fn extract_error(status: u16, headers: &Map<String, Value>, body: Option<&Value>) -> Value {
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
    if lb.contains("glibc_2.38")
        || lb.contains("glibc_2.39")
        || lb.contains("glibc 2.36")
        || (lb.contains("ld-linux") && lb.contains("not found"))
    {
        message = "本地 cli-hop 内核未就绪：当前系统 Debian 12 / glibc 2.36 不兼容该内核版本；为避免触发 OAuth 额外计费未降级直连。".into();
    } else if has_word(
        &blob,
        &[
            "rust_unavailable",
            "bin_missing",
            "kernel_binary",
            "kernel_start_failed",
            "kernel_health",
            "kernel.sock",
        ],
    ) {
        message = "本地 cli-hop 内核未就绪，请检查实例运行状态或尝试「恢复服务」；为避免触发 OAuth 额外计费未降级直连。".into();
    } else if has_word(&blob, &["no free slot", "slot_busy"]) {
        message =
            "实例本地并发已占满（非 Anthropic 上游故障），通常因前序中断会话尚未释放并发位所致。"
                .into();
    } else if lb.contains("provider error:")
        && lb[lb.find("provider error:").unwrap()..].contains("connection error")
    {
        message =
            "实例本地内核连接失败（非 Anthropic 上游故障），已清理异常进程，可直接重试。".into();
    } else if status == 429
        && (message == "Error"
            || message.to_lowercase().contains("rate_limit")
            || message == "upstream error")
    {
        message = "上游返回 429 限流（OAuth 额外计费限制或当前模型额度耗尽）。".into();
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

fn log_line(log: &mut Vec<Value>, now: i64, level: &str, message: String) {
    log.push(json!({ "at": vm2_slot::util::iso_from_ms(now), "level": level, "message": message }));
}

/// `runVmTestChat(opts)` for a Claude slot.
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
    // normalizeInferenceEngine: every value (and none) resolves to `rust` → cli-hop.
    let engine = "rust".to_owned();
    let cli_hop = true;
    let dataplane =
        vm2_slot::engine::resolve_kernel_dataplane(&js_vm, &js_routing).unwrap_or("wrap");
    let crag_v = if dataplane == "crag" {
        vm2_slot::engine::resolve_crag_kernel_version(&js_vm, &js_routing)
    } else {
        None
    };
    let route = match (dataplane, crag_v) {
        ("crag", Some("v2")) => "CRAG v2 原生内核",
        ("crag", _) => "CRAG（旧配置已退役）",
        ("cc", _) => "wrap kernel（旧 cc 配置已退役）",
        _ => "cli-node + wrap kernel",
    };
    log_line(
        &mut log,
        now(),
        "info",
        if cli_hop {
            format!("推理 {engine} / {route}")
        } else {
            format!("推理 {engine} / http hop")
        },
    );
    let cred = credential_mode(vm);
    let has_cred = {
        let c = vm.get("claude");
        vm2_panel::handlers::slots::summary::has_access_presence(c)
            || vm2_panel::handlers::slots::summary::has_refresh_presence(c)
    };
    if !has_cred {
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
    let suffix = if dataplane == "crag" {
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
    if model.is_empty() {
        model = i
            .default_model
            .filter(|m| !m.is_empty())
            .unwrap_or("claude-haiku-4-5-20251001")
            .to_owned();
    }
    log_line(&mut log, now(), "info", format!("模型 {model}"));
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
    let entry = i.policy.entry(&model);
    let params = entry.get("params").cloned().unwrap_or(json!({}));
    let caps = entry.get("capabilities").cloned().unwrap_or(json!({}));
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
    let adaptive = caps.get("requires_adaptive") == Some(&Value::Bool(true))
        || caps.get("thinking_mode") == Some(&json!("adaptive_only"));
    log_line(
        &mut log,
        now(),
        "info",
        format!(
            "prompt={} max_tokens={} thinking={}",
            vm2_core::jscompat_local::utf16_prefix(
                &serde_json::to_string(&prompt).unwrap_or_default(),
                120
            ),
            crate::js::num_to_string(max_tokens),
            if caps.get("requires_adaptive") == Some(&Value::Bool(true)) {
                "adaptive"
            } else {
                "off"
            }
        ),
    );
    let inbound = json!({
        "model": model,
        "max_tokens": crate::js::num(max_tokens),
        "stream": true,
        "temperature": 1,
        "thinking": { "type": if adaptive { "adaptive" } else { "disabled" } },
        "messages": [{ "role": "user", "content": prompt }],
    });
    log_line(
        &mut log,
        now(),
        "info",
        format!("入站 ua={TEST_USER_AGENT} beta=(none) identity=slot"),
    );
    log_line(
        &mut log,
        now(),
        "info",
        format!("入站请求 POST /v1/messages（定向实例 {vm_id}，经网关标准用户路径）"),
    );
    let t = number(i.timeout_ms);
    let timeout_ms = (if t.is_finite() && t != 0.0 {
        t
    } else {
        90_000.0
    })
    .clamp(10_000.0, 180_000.0) as u64;
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "application/json".into()),
        ("authorization".into(), format!("Bearer {api_key}")),
        ("x-api-key".into(), api_key.clone()),
        ("x-kin-vm".into(), vm_id.clone()),
        ("x-session-id".into(), String::new()),
        ("user-agent".into(), TEST_USER_AGENT.into()),
        ("anthropic-version".into(), "2023-06-01".into()),
        ("accept".into(), "text/event-stream".into()),
    ];
    for (k, v) in i.extra_headers {
        let k = k.to_lowercase();
        headers.retain(|(h, _)| *h != k);
        headers.push((k, (*v).to_owned()));
    }
    let req = ChatRequest {
        path: "/v1/messages",
        headers,
        body: inbound.clone(),
        timeout_ms,
    };
    let consumed = match transport.send(&req).await {
        Ok(reply) => consume(&reply),
        Err(e) => Consumed {
            ok: false,
            status: 0,
            headers: Map::new(),
            body: json!({ "error": {
                "type": if e.aborted { "cancelled" } else { "worker_error" },
                "code": if e.aborted { "aborted".to_owned() } else if e.code.is_empty() { "fetch_error".to_owned() } else { e.code.clone() },
                "message": if e.aborted { "loopback /v1/messages timed out".to_owned() } else { vm2_core::jscompat_local::utf16_prefix(&e.message, 300).to_owned() },
            } }),
            text: String::new(),
            usage: Value::Null,
            stop_reason: Value::Null,
            model: Value::Null,
            vm_id: Value::Null,
        },
    };
    let duration = now() - started;
    let text = if !consumed.text.is_empty() {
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
        extract_error(consumed.status, &consumed.headers, Some(&consumed.body))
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
        "text": if text.is_empty() { Value::Null } else { json!(vm2_core::jscompat_local::utf16_prefix(&text, 4000)) },
        "body": if consumed.ok { consumed.body.clone() } else { Value::Null },
        "error": if consumed.ok { Value::Null } else { err },
        "duration_ms": duration,
        "via": "v1-loopback",
        "credential_mode": cred,
        "inference_engine": engine,
        "dataplane": dataplane,
        "official_cc_inference": if cli_hop { "cli-hop" } else { "http" },
        "debug": {
            "path": "/v1/messages",
            "pin_vm": vm_id,
            "inbound_ua": TEST_USER_AGENT,
            "inbound_beta": null,
            "inbound_class": if cli_hop { "cli_hop_passthrough" } else if cred == "apikey" { "unofficial_apikey" } else if cred == "setup-token" || cred == "official-setup-token" { "unofficial_setup_token" } else { "unofficial_oauth" },
            "rewritten": false,
            "thinking": inbound["thinking"]["type"],
            "hit_vm": consumed.vm_id,
            "upstream_model": if truthy(Some(&consumed.model)) { consumed.model.clone() } else { consumed.body.get("model").cloned().unwrap_or(Value::Null) },
            "inference_engine": engine,
            "dataplane": dataplane,
            "official_cc_inference": if cli_hop { "cli-hop" } else { "http" },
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
