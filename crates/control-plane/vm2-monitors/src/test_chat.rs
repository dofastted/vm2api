use serde_json::{Map, Value, json};
use vm2_sched_helpers::dataplane::model_policy::ModelPolicy;
use vm2_slotjobs::world::BoxFut;

use crate::js::{number, path, present, string, trim, truthy};

mod models;
mod reply;

use models::is_gpt;
pub use models::{default_gpt_test_model, default_test_model, validate_official_model};
use reply::{consume, extract_error, extract_text};

const DEFAULT_PROMPT: &str = "hello";
const DEFAULT_MAX_TOKENS: f64 = 64.0;
pub const TEST_USER_AGENT: &str = "kin-console-test/1.0";
pub const CODEX_CATALOG_ORIGINATOR: &str = "codex_cli_rs";
pub const CODEX_CATALOG_DEFAULT_VERSION: &str = "0.180.0";
pub const DEFAULT_CODEX_REASONING_EFFORT: &str = "medium";

#[derive(Clone, Debug, PartialEq)]
pub struct ChatRequest {
    pub path: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Value,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatReply {
    pub status: u16,
    pub headers: Map<String, Value>,
    pub content_type: String,
    pub body: Vec<u8>,
}

pub trait ChatTransport: Send + Sync {
    fn send<'a>(&'a self, req: &'a ChatRequest) -> BoxFut<'a, Result<ChatReply, TransportError>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransportError {
    pub aborted: bool,
    pub code: String,
    pub message: String,
}

pub struct ChatInputs<'a> {
    pub vm: Option<&'a Value>,
    pub vm_id: &'a str,
    pub routing: &'a Value,
    pub policy: &'a ModelPolicy,
    pub gpt_policy: Option<&'a Value>,
    pub api_key: &'a str,
    pub model: &'a str,
    pub prompt: &'a str,
    pub max_tokens: Option<&'a Value>,
    pub reasoning_effort: Option<&'a str>,
    pub timeout_ms: Option<&'a Value>,
    pub extra_headers: &'a [(&'a str, &'a str)],
    pub now: &'a (dyn Fn() -> i64 + Send + Sync),
    pub default_model: Option<&'a str>,
    pub codex_has_credential: Option<bool>,
    pub codex_catalog_version: Option<Result<&'a str, &'a str>>,
    pub require_codex_terminal: bool,
    pub extra_input_content: Option<&'a [Value]>,
    pub skip_model_policy_check: bool,
    pub max_text_chars: Option<usize>,
}

fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { string(v) } else { String::new() }
}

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

// Graded probes must exclude intermediate commentary.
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

    mod cases;
}
