//! MISC2 (A16): `GET /api/panel/vms/:id/diagnose` = `diagnoseSlotServices(vm, { projectRoot,
//! routing, watchdog, internal })` (slot-recovery.mjs:400). Read-only: never starts, restarts or
//! writes anything.
//!
//! Checks in Node's order: `record` (:136), `credential` (:142), [node slots: the cluster link /
//! relay], `egress` (:202), `container` (:244), `kernel` (:285), `watchdog` (:362), `schedule`
//! (:375); `first_failure` = the first `error`.

use crate::cp_wire::host::HostPlane;
use crate::cp_wire::probe::HelperCheck;
use crate::cp_wire::slots::{HostEgress, SlotPlane};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use vm2_proxyprobe::probe::EgressHelper as _;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};

/// What the checks read besides the record.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// `slotEngine(vm, routing)`.
    pub engine: String,
    /// `vmHasSchedulableCredential(vm, projectRoot)`.
    pub has_credential: bool,
    /// `isCredentialRefreshFailed({ vm, now })`.
    pub refresh_failed: bool,
    /// The exit's helper (`egressListening(projectRoot, proxy.id)`: `{ ok, reason, pending }`), or
    /// the local row's masquerade network (`localEgressStatus(proxy)`: `{ ok }` / null).
    pub egress: Value,
    /// File name of the resolved exit helper program (`kin-proxy`, or a custom program).
    pub egress_bin: String,
    /// `inspectSlotContainer(vm)` (`{ exists, running, restarting, restart_count, status,
    /// exit_code, oom_killed, error, finished_at, log_tail }`).
    pub container: Value,
    /// `rustKernelHealth(exec, { timeoutMs: 1500 })`.
    pub kernel_health: Value,
    /// `kernelFaults.get(vm.id)`.
    pub fault: Option<String>,
    /// `watchdog.restartsInWindow(vm.id)`.
    pub restarts: usize,
    /// Node slots: the link / relay checks (already in Node's shape) and whether SSH is down
    /// (`data_path === 'direct'`); `None` for a control-plane slot.
    pub node: Option<NodeFacts>,
    /// Admin caller (raw, secret-masked text allowed).
    pub internal: bool,
    /// Host-first Codex slot (`usesHostCodexRuntime`): no Docker/KVM container required.
    pub host_codex: bool,
}

/// The cluster half of a node slot's diagnosis.
#[derive(Clone, Debug, Default)]
pub struct NodeFacts {
    pub checks: Vec<Value>,
    pub ssh_unavailable: bool,
    /// The node's exit container (`{ exists, running, status }`), `None` = not inspected.
    pub remote_egress: Option<Value>,
}

/// `check(id, label, status, code, message, detail)`.
pub fn check(
    id: &str,
    label: &str,
    status: &str,
    code: Option<&str>,
    message: String,
    detail: Option<Map<String, Value>>,
) -> Value {
    let mut o = Map::new();
    o.insert("id".into(), json!(id));
    o.insert("label".into(), json!(label));
    o.insert("status".into(), json!(status));
    o.insert("code".into(), code.map_or(Value::Null, |c| json!(c)));
    o.insert("message".into(), json!(message));
    if let Some(d) = detail.filter(|d| !d.is_empty()) {
        o.insert("detail".into(), Value::Object(d));
    }
    Value::Object(o)
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn s(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => js_num(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::Bool(b)) => b.to_string(),
        Some(other) => other.to_string(),
    }
}

/// `String(n)` for the numbers these messages carry.
fn js_num(n: f64) -> String {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{}", n as i64)
    } else if n.is_nan() {
        "NaN".into()
    } else {
        format!("{n}")
    }
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(t)) => t.trim().parse().unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(_) => f64::NAN,
    }
}

static RE_URL_AUTH: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)([a-z][A-Za-z0-9_+.\-]*://)[^/@\s]+@").expect("re"));
static RE_AUTH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)((?:bearer|basic)\s+)[A-Za-z0-9_.~+/=\-]+").expect("re")
});
// A Cookie header is a `;`-separated list of `name=value` pairs, and a pair's value may itself
// be quoted (RFC 6265 `name="value"`): the whole header value is masked, not just up to the
// first pair or the first quote (#4635 review P2-3). The key, then [`cookie_value_span`].
static RE_COOKIE_KEY: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?i)\\?["']?(?:set-)?cookie\\?["']?\s*[:=]\s*"#).expect("re")
});
// A cookie value without an enclosing quote: plain octets and quoted pair values (`="…"`, or
// `=\"…\"` inside an escaped JSON string). An apostrophe is a valid cookie octet.
static RE_COOKIE_BARE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"^(?:=\\*"[^"\\\r\n]*\\*"|[^"\r\n\\])+"#).expect("re"));
// `\\?` before each quote: kernel and upstream errors often embed a body as an escaped JSON
// string (`\"refresh_token\":\"…\"`); the value stops at the escaping backslash.
static RE_SECRET: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)(\\?["']?(?:[a-z_]*token|\brt|api[_-]?key|secret|password|passwd|authorization|cookie|session[_-]?key)\\?["']?\s*[:=]\s*\\?["']?)[^"'\s,;&}\\]+"#,
    )
    .expect("re")
});
// JSON strings may contain whitespace, delimiters and escaped quotes. Process them before
// the unquoted key/value matcher, including a JSON object embedded in an error string.
static RE_JSON_PASSWORD: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)(\\?"(?:password|passwd)\\?"\s*:\s*)(?:"(?:[^"\\]|\\.)*"|\\"[^\r\n]*?\\")"#,
    )
    .expect("re")
});
static RE_SK: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)(?-u:\b)sk-[A-Za-z0-9_\-]{6,}").expect("re"));

/// `redactSecrets(text)` (slot-recovery.mjs:51), masking more than Node: values inside escaped
/// JSON and every pair of a Cookie header.
pub fn redact_secrets(text: &str) -> String {
    let t = RE_URL_AUTH.replace_all(text, "${1}***@");
    let t = RE_AUTH.replace_all(&t, "${1}***");
    let t = RE_JSON_PASSWORD.replace_all(&t, "${1}***");
    let t = redact_cookie_values(&t);
    let t = RE_SECRET.replace_all(&t, "${1}***");
    RE_SK.replace_all(&t, "sk-***").into_owned()
}

/// Mask the value of every Cookie / Set-Cookie header or field in `text`, keeping the quote it
/// opens with.
fn redact_cookie_values(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(m) = RE_COOKIE_KEY.find(rest) {
        out.push_str(&rest[..m.end()]);
        let value = &rest[m.end()..];
        let (open, len) = cookie_value_span(value);
        out.push_str(open);
        if len > 0 {
            out.push_str("***");
        }
        rest = &value[open.len() + len..];
    }
    out.push_str(rest);
    out
}

/// The quote a cookie value opens with (`"`, `'`, or one of them escaped once, as in an escaped
/// JSON string) and the length of the value after it. A quoted value ends at the same quote not
/// escaped any further (a quote inside it, around a pair value, is escaped one level deeper) or
/// at the end of the line; a bare value is [`RE_COOKIE_BARE`].
fn cookie_value_span(value: &str) -> (&str, usize) {
    // An apostrophe may start the cookie name and occur again inside its value. There is no
    // unambiguous closing apostrophe in a raw HTTP header, so mask through the line break.
    if value.starts_with('\'') {
        return ("", value.find(['\r', '\n']).unwrap_or(value.len()));
    }
    let Some(quote) = ["\\\"", "\\'", "\"", "'"]
        .into_iter()
        .find(|q| value.starts_with(q))
    else {
        return ("", RE_COOKIE_BARE.find(value).map_or(0, |m| m.end()));
    };
    let body = &value[quote.len()..];
    let line_end = body.find(['\r', '\n']).unwrap_or(body.len());
    let mut from = 0;
    while let Some(i) = body[from..line_end].find(quote) {
        let at = from + i;
        if !body[..at].ends_with('\\') {
            return (&value[..quote.len()], at);
        }
        from = at + quote.len();
    }
    (&value[..quote.len()], line_end)
}

/// `recordCheck(vm)`.
pub fn record_check(vm: &Value) -> Value {
    let status = s(vm.get("status")).to_lowercase();
    match status.as_str() {
        "running" => check(
            "record",
            "槽位状态",
            "ok",
            None,
            "记录为运行中".into(),
            None,
        ),
        "stopped" => check(
            "record",
            "槽位状态",
            "error",
            Some("vm_stopped"),
            "槽位已关机，恢复服务会把它开机".into(),
            None,
        ),
        _ => check(
            "record",
            "槽位状态",
            "error",
            Some("vm_not_running"),
            format!(
                "记录状态为 {}，不是运行中",
                if status.is_empty() { "未知" } else { &status }
            ),
            None,
        ),
    }
}

/// `vmHasSchedulableCredential(vm, projectRoot)` (vm-registry.mjs:758-770):
/// Codex slots check `codex-credentials.json` (`accounts[0]`) and `vm.codex`; Claude slots check
/// `vm.claude`, then an unexpired access token or no recorded refresh failure.
pub fn vm_has_schedulable_credential(project_root: &Path, vm: &Value, now: f64) -> bool {
    if vm2_slot::kind::is_codex_vm(&from_serde(vm)) {
        return crate::cp_routes::vm_codex::has_codex_credential(project_root, vm);
    }
    if !vm2_oauth::monitor::has_credential_presence(vm.get("claude")) {
        return false;
    }
    let exp = vm2_oauth::credfile::expires_at_to_ms(vm.pointer("/claude/expires_at"));
    if exp != 0.0 && exp > now {
        return true;
    }
    !vm2_panel::handlers::slots::availability::credential_refresh_failed_for_vm(vm, now)
}

/// `isCredentialRefreshFailed({ vm, now })` scoped to the slot's real platform so a Codex slot's
/// `vm.claude` stub (`refresh_error: "credential_required"`) is never misread.
pub fn vm_credential_refresh_failed(vm: &Value, now: f64) -> bool {
    if vm2_slot::kind::is_codex_vm(&from_serde(vm)) {
        if vm.pointer("/codex/refresh_error").and_then(Value::as_str) == Some("oauth_revoked") {
            return true;
        }
        let mut codex_view = vm.as_object().cloned().unwrap_or_default();
        codex_view.remove("claude");
        if let Some(cx @ Value::Object(_)) = vm.get("codex") {
            codex_view.insert("claude".into(), cx.clone());
        }
        return vm2_panel::handlers::slots::availability::credential_refresh_failed_for_vm(
            &Value::Object(codex_view),
            now,
        );
    }
    vm2_panel::handlers::slots::availability::credential_refresh_failed_for_vm(vm, now)
}

/// `credentialCheck(vm, projectRoot)`.
pub fn credential_check(has_credential: bool, refresh_failed: bool) -> Value {
    if has_credential {
        return check(
            "credential",
            "凭证",
            "ok",
            None,
            "已导入可用凭证".into(),
            None,
        );
    }
    if refresh_failed {
        check(
            "credential",
            "凭证",
            "error",
            Some("credential_refresh_failed"),
            "凭证已失效且刷新失败；请重新登录 / 导入凭证".into(),
            None,
        )
    } else {
        check(
            "credential",
            "凭证",
            "error",
            Some("no_credential"),
            "未导入可用凭证；请登录 / 导入凭证".into(),
            None,
        )
    }
}

/// `hasBoundExit(proxy)` (egress.mjs:257).
pub fn has_bound_exit(proxy: Option<&Value>) -> bool {
    let js = proxy.map(vm2_slot::json_bridge::from_serde);
    if vm2_slot::naming::is_local_egress_proxy(js.as_ref()) {
        return true;
    }
    let Some(p) = proxy.filter(|p| p.is_object()) else {
        return false;
    };
    if truthy(p.get("url")) {
        return true;
    }
    truthy(p.get("host")) && truthy(p.get("port"))
}

/// `egressCheck(vm, projectRoot, probes, { sshUnavailable })` for a Claude slot.
pub fn egress_check(vm: &Value, f: &Facts, ipv6_enabled: bool) -> Value {
    const LABEL: &str = "出口代理 / 出口桥";
    let proxy = vm.get("proxy");
    if !has_bound_exit(proxy) {
        return check(
            "egress",
            LABEL,
            "error",
            Some("proxy_required"),
            "未绑定出口代理".into(),
            None,
        );
    }
    let js = proxy.map(vm2_slot::json_bridge::from_serde);
    if let Some(b) = vm2_slot::socks::proxy_blocked_reason(js.as_ref(), ipv6_enabled) {
        return check(
            "egress",
            LABEL,
            "error",
            Some("proxy_blocked"),
            format!("出口被策略禁用：{b}"),
            None,
        );
    }
    let local = vm2_slot::naming::is_local_egress_proxy(js.as_ref());
    let pid = s(proxy.and_then(|p| p.get("id")));
    if f.host_codex {
        let msg = if local {
            "宿主机 Codex 内核走本机直连出口".into()
        } else {
            format!("宿主机 Codex 内核直接走代理（{pid}）")
        };
        return check("egress", LABEL, "ok", None, msg, None);
    }
    if let Some(node) = &f.node {
        if node.ssh_unavailable {
            return check(
                "egress",
                LABEL,
                "warn",
                Some("egress_unverified"),
                "SSH 未连接，无法检查节点出口".into(),
                None,
            );
        }
        if local {
            return check("egress", LABEL, "ok", None, "节点本地出口".into(), None);
        }
        let Some(eg) = node.remote_egress.clone() else {
            return check(
                "egress",
                LABEL,
                "warn",
                Some("egress_unverified"),
                "未检查节点出口容器".into(),
                None,
            );
        };
        if truthy(eg.get("running")) {
            return check(
                "egress",
                LABEL,
                "ok",
                None,
                format!("节点出口容器运行中（{pid}）"),
                None,
            );
        }
        let why = if truthy(eg.get("exists")) {
            format!("未运行（{}）", s(eg.get("status")))
        } else {
            "不存在".into()
        };
        return check(
            "egress",
            LABEL,
            "error",
            Some("egress_down"),
            format!("节点出口容器{why}"),
            None,
        );
    }
    if local {
        if truthy(f.egress.get("ok")) {
            return check(
                "egress",
                LABEL,
                "ok",
                None,
                "本机直连出口网络存在".into(),
                None,
            );
        }
        return check(
            "egress",
            LABEL,
            "error",
            Some("egress_network_missing"),
            "本机出口网络 kin-eg-px-local 不存在".into(),
            None,
        );
    }
    if truthy(f.egress.get("ok")) {
        return check(
            "egress",
            LABEL,
            "ok",
            None,
            format!("出口桥 {} 运行中（{pid}）", f.egress_bin),
            None,
        );
    }
    let reason = f.egress.get("reason").filter(|r| truthy(Some(r)));
    if truthy(f.egress.get("pending")) {
        return check(
            "egress",
            LABEL,
            "warn",
            Some("egress_unverified"),
            format!("暂时无法确认本机出口桥 {} 的状态（{pid}）", f.egress_bin),
            None,
        );
    }
    let why = if reason.and_then(Value::as_str) == Some("not_listening") {
        "进程在但未监听"
    } else {
        "进程不在"
    };
    let mut d = Map::new();
    d.insert("reason".into(), reason.cloned().unwrap_or(Value::Null));
    check(
        "egress",
        LABEL,
        "error",
        Some("egress_down"),
        format!("本机出口桥 {} {why}（{pid}）", f.egress_bin),
        Some(d),
    )
}

/// `inspectSlotContainer(vm)` from an Engine inspect answer (`None` = no such container).
pub fn container_state(info: Option<&Value>) -> Value {
    let Some(info) = info else {
        return json!({ "exists": false, "running": false });
    };
    let st = info.get("State").cloned().unwrap_or(json!({}));
    let restarting = st.get("Restarting") == Some(&Value::Bool(true));
    let running = st.get("Running") == Some(&Value::Bool(true)) && !restarting;
    let finite = |v: Option<&Value>| {
        v.and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .map_or(Value::Null, |n| json!(n as i64))
    };
    let or_null = |v: Option<&Value>| {
        v.filter(|x| truthy(Some(x)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    json!({
        "exists": true,
        "running": running,
        "restarting": restarting,
        "restart_count": finite(info.get("RestartCount")),
        "status": or_null(st.get("Status")),
        "exit_code": finite(st.get("ExitCode")),
        "oom_killed": st.get("OOMKilled") == Some(&Value::Bool(true)),
        "error": or_null(st.get("Error")),
        "finished_at": or_null(st.get("FinishedAt")),
        "log_tail": [],
    })
}

/// `containerCheck(vm, probes, internal)`.
pub fn container_check(st: &Value, internal: bool) -> Value {
    const LABEL: &str = "槽位容器";
    if truthy(st.get("running")) {
        return check("container", LABEL, "ok", None, "运行中".into(), None);
    }
    if !truthy(st.get("exists")) {
        return check(
            "container",
            LABEL,
            "error",
            Some("container_missing"),
            "容器不存在".into(),
            None,
        );
    }
    let status = st.get("status").filter(|v| truthy(Some(v)));
    let mut bits = vec![format!(
        "状态 {}",
        status.map_or_else(|| "unknown".to_owned(), |v| s(Some(v)))
    )];
    let present = |k: &str| st.get(k).is_some_and(|v| !v.is_null());
    if present("exit_code") {
        bits.push(format!("退出码 {}", s(st.get("exit_code"))));
    }
    let restarting = truthy(st.get("restarting"));
    if restarting && present("restart_count") {
        bits.push(format!("已重启 {} 次", s(st.get("restart_count"))));
    }
    if truthy(st.get("oom_killed")) {
        bits.push("内存不足被杀".into());
    }
    let tail: Vec<String> = if internal {
        st.get("log_tail")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|l| redact_secrets(&s(Some(l)))).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if internal && truthy(st.get("error")) {
        bits.push(redact_secrets(&s(st.get("error"))));
    }
    let why = match tail.last() {
        Some(l) => format!("；最后日志：{l}"),
        None if internal => String::new(),
        None => "；详细日志请联系管理员查看".into(),
    };
    let (code, lead) = if restarting {
        ("container_crash_loop", "容器反复崩溃重启")
    } else {
        ("container_stopped", "容器未运行")
    };
    let mut d = Map::new();
    for k in [
        "status",
        "exit_code",
        "restart_count",
        "oom_killed",
        "finished_at",
    ] {
        d.insert(k.into(), st.get(k).cloned().unwrap_or(Value::Null));
    }
    if internal {
        d.insert("log_tail".into(), json!(tail));
    }
    check(
        "container",
        LABEL,
        "error",
        Some(code),
        format!("{lead}：{}{why}", bits.join("，")),
        Some(d),
    )
}

/// `rustKernelBusy(health)` (rust-kernel-client.mjs:1079).
pub fn rust_kernel_busy(h: &Value) -> bool {
    if !vm2_kernelops::health::process_up(h) {
        return false;
    }
    if h.get("healthy") == Some(&Value::Bool(false))
        || h.get("license_valid") == Some(&Value::Bool(false))
    {
        return false;
    }
    if h.get("recovering") == Some(&Value::Bool(true)) {
        return true;
    }
    if vm2_kernelops::health::cli_ready(h) {
        return false;
    }
    let variant = h
        .get("runtime_variant")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if variant == "crag-v2" {
        let pos = |k: &str| num(h.get(k)) > 0.0;
        return pos("active")
            || pos("waiting")
            || pos("queued")
            || h.get("pids")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
    }
    let pid = num(h.get("cli_pid"));
    pid.is_finite() && pid > 0.0
}

/// `kernelCheck(vm, projectRoot, engine, hasCredential, probes, internal)`.
pub fn kernel_check(engine: &str, has_credential: bool, health: &Value, internal: bool) -> Value {
    const LABEL: &str = "推理内核";
    if engine == "codex" {
        if health.get("ok") == Some(&Value::Bool(true)) {
            let mode = health
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("shared");
            let mut detail = Map::new();
            detail.insert("mode".into(), json!(mode));
            if let Some(st) = health.get("status") {
                detail.insert("status".into(), st.clone());
            }
            // #4550: the shared daemon does not know the account, but a live per-slot kernel
            // serves the slot. Not a failure; show the real mode and the missing registration.
            if let Some(missing) = health.get("shared_account").and_then(Value::as_str) {
                let configured = health
                    .get("configured_mode")
                    .and_then(Value::as_str)
                    .unwrap_or("shared");
                detail.insert("configured_mode".into(), json!(configured));
                detail.insert("shared_account".into(), json!(missing));
                return check(
                    "kernel",
                    LABEL,
                    "warn",
                    Some("codex_kernel_per_slot_fallback"),
                    "Codex 独立内核在线（共享内核中未注册该槽位账号，当前由独立内核服务）".into(),
                    Some(detail),
                );
            }
            return check(
                "kernel",
                LABEL,
                "ok",
                None,
                format!("Codex 宿主机内核在线（{mode}）"),
                Some(detail),
            );
        }
        if !has_credential {
            return check(
                "kernel",
                LABEL,
                "skip",
                None,
                "未导入凭证，Codex 内核按设计暂未激活账号".into(),
                None,
            );
        }
        if health.get("idle") == Some(&Value::Bool(true)) {
            let mode = health
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("shared");
            let mut detail = Map::new();
            detail.insert("mode".into(), json!(mode));
            if let Some(missing) = health.get("shared_account").and_then(Value::as_str) {
                detail.insert("shared_account".into(), json!(missing));
            }
            let msg = if mode == "shared" {
                "Codex 槽位尚未注册到共享内核，下一次请求会自动拉起"
            } else {
                "Codex 内核当前未运行，下一次请求会自动拉起"
            };
            return check(
                "kernel",
                LABEL,
                "warn",
                Some("codex_kernel_idle"),
                msg.into(),
                Some(detail),
            );
        }
        let reason = health
            .get("error")
            .or_else(|| health.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("codex_kernel_unhealthy");
        let msg = if internal {
            format!("Codex 内核异常：{}", redact_secrets(reason))
        } else {
            "Codex 内核未响应或账号未就绪".into()
        };
        return check(
            "kernel",
            LABEL,
            "error",
            Some("codex_kernel_unhealthy"),
            msg,
            None,
        );
    }
    if engine != "rust" {
        return check(
            "kernel",
            LABEL,
            "skip",
            None,
            format!("推理引擎 {engine}，不检查内核"),
            None,
        );
    }
    let h = (!health.is_null()).then_some(health);
    let p = vm2_panel::handlers::slots::detail::to_public_kernel_health(h);
    let mut detail = Map::new();
    for k in ["ready_slots", "closed_slots", "cli_restarts", "cli_pid"] {
        detail.insert(k.into(), p.get(k).cloned().unwrap_or(Value::Null));
    }
    if !truthy(p.get("process_up")) {
        if !has_credential {
            return check(
                "kernel",
                LABEL,
                "skip",
                None,
                "未导入凭证，内核按设计不启动".into(),
                None,
            );
        }
        let mut d = Map::new();
        d.insert(
            "error_code".into(),
            p.get("error_code").cloned().unwrap_or(Value::Null),
        );
        return check(
            "kernel",
            LABEL,
            "error",
            Some("kernel_down"),
            "内核进程未响应（kernel.sock 无应答）".into(),
            Some(d),
        );
    }
    if !truthy(p.get("healthy")) {
        let msg = if internal {
            let r = p
                .get("unhealthy_reason")
                .filter(|v| truthy(Some(v)))
                .map_or_else(|| "原因未上报".to_owned(), |v| s(Some(v)));
            format!("内核已放弃自恢复：{}", redact_secrets(&r))
        } else {
            "内核已放弃自恢复（CLI 多次重启仍失败）".into()
        };
        return check(
            "kernel",
            LABEL,
            "error",
            Some("kernel_unhealthy"),
            msg,
            Some(detail),
        );
    }
    if health.get("license_valid") == Some(&Value::Bool(false)) {
        return check(
            "kernel",
            LABEL,
            "error",
            Some("license_invalid"),
            "CRAG 内核授权不可用".into(),
            Some(detail),
        );
    }
    if truthy(p.get("recovering")) {
        return check(
            "kernel",
            LABEL,
            "warn",
            Some("kernel_recovering"),
            "内核正在重启 CLI，稍后自动恢复".into(),
            Some(detail),
        );
    }
    if health.get("ready") == Some(&Value::Bool(false)) {
        return check(
            "kernel",
            LABEL,
            "error",
            Some("kernel_not_ready"),
            "内核在线但尚未就绪".into(),
            Some(detail),
        );
    }
    let ready = p.get("ready_slots").and_then(Value::as_f64);
    let closed = p.get("closed_slots").and_then(Value::as_f64);
    if ready == Some(0.0) {
        if closed.is_some_and(|c| c > 0.0) {
            return check(
                "kernel",
                LABEL,
                "error",
                Some("kernel_slots_closed"),
                format!(
                    "所有会话槽均已闭合（{} 个槽闭合），无可用会话槽",
                    js_num(closed.unwrap_or(0.0))
                ),
                Some(detail),
            );
        }
        if rust_kernel_busy(health) {
            return check(
                "kernel",
                LABEL,
                "warn",
                Some("kernel_busy"),
                "所有会话槽都在忙".into(),
                Some(detail),
            );
        }
        return check(
            "kernel",
            LABEL,
            "error",
            Some("kernel_no_cli"),
            "内核在线但 CLI 未运行，没有可用会话槽".into(),
            Some(detail),
        );
    }
    if let Some(c) = closed.filter(|c| *c > 0.0) {
        return check(
            "kernel",
            LABEL,
            "warn",
            Some("kernel_degraded"),
            format!(
                "内核降级：存在 {} 个异常闭合槽位（可用会话槽 {}）",
                js_num(c),
                ready.map_or_else(|| "null".to_owned(), js_num)
            ),
            Some(detail),
        );
    }
    let slots = ready.map_or_else(String::new, |r| format!("，可用会话槽 {}", js_num(r)));
    check(
        "kernel",
        LABEL,
        "ok",
        None,
        format!("内核在线{slots}"),
        Some(detail),
    )
}

/// `watchdogCheck(vm, engine, watchdog, internal)`.
pub fn watchdog_check(engine: &str, fault: Option<&str>, restarts: usize, internal: bool) -> Value {
    const LABEL: &str = "自动恢复";
    if engine != "rust" {
        return check(
            "watchdog",
            LABEL,
            "skip",
            None,
            "仅 rust 内核槽有自动恢复".into(),
            None,
        );
    }
    if let Some(f) = fault.filter(|f| !f.is_empty()) {
        let why = if internal {
            format!("：{}", redact_secrets(f))
        } else {
            String::new()
        };
        return check(
            "watchdog",
            LABEL,
            "error",
            Some("kernel_faulted"),
            format!("自动重启已用尽，已停止调度{why}"),
            None,
        );
    }
    if restarts > 0 {
        return check(
            "watchdog",
            LABEL,
            "warn",
            Some("watchdog_restarting"),
            format!("近一小时已自动重启容器 {restarts} 次"),
            None,
        );
    }
    check("watchdog", LABEL, "ok", None, "无故障记录".into(), None)
}

/// `scheduleCheck(vm)`.
pub fn schedule_check(vm: &Value) -> Value {
    if vm.get("schedulable") != Some(&Value::Bool(false)) {
        return check("schedule", "调度", "ok", None, "参与调度".into(), None);
    }
    let r = vm.get("schedule_disabled_reason");
    let why = if truthy(r) {
        format!("（{}）", s(r))
    } else {
        String::new()
    };
    check(
        "schedule",
        "调度",
        "warn",
        Some("schedule_off"),
        format!("未参与号池调度{why}；模型测试仍会直连该槽"),
        None,
    )
}

/// The diagnosis document (without `checked_at`, which the caller stamps).
pub fn diagnose(vm: &Value, f: &Facts, ipv6_enabled: bool) -> Value {
    let credential_available = f.has_credential && (f.engine != "codex" || !f.refresh_failed);
    let mut checks = vec![
        record_check(vm),
        credential_check(credential_available, f.refresh_failed),
    ];
    if let Some(n) = &f.node {
        checks.extend(n.checks.iter().cloned());
    }
    checks.push(egress_check(vm, f, ipv6_enabled));
    if f.host_codex {
        let has_id = truthy(vm.pointer("/codex/installation_id")) || truthy(vm.get("device_id"));
        checks.push(if has_id {
            check(
                "identity",
                "槽位身份",
                "ok",
                None,
                "宿主机 Codex 身份已初始化".into(),
                None,
            )
        } else {
            check(
                "identity",
                "槽位身份",
                "warn",
                Some("identity_missing"),
                "缺少 Codex device_id / installation_id，启动时将自动补全".into(),
                None,
            )
        });
    } else {
        checks.push(match &f.node {
            Some(n) if n.ssh_unavailable => check(
                "container",
                "槽位容器",
                "warn",
                Some("container_unverified"),
                "SSH 未连接，无法检查容器状态".into(),
                None,
            ),
            _ => container_check(&f.container, f.internal),
        });
    }
    checks.push(kernel_check(
        &f.engine,
        f.has_credential,
        &f.kernel_health,
        f.internal,
    ));
    checks.push(watchdog_check(
        &f.engine,
        f.fault.as_deref(),
        f.restarts,
        f.internal,
    ));
    checks.push(schedule_check(vm));
    let failed = checks
        .iter()
        .find(|c| c.get("status").and_then(Value::as_str) == Some("error"))
        .and_then(|c| c.get("id").cloned());
    json!({
        "vm_id": vm.get("id").cloned().unwrap_or(Value::Null),
        "ok": failed.is_none(),
        "engine": f.engine,
        "placement": if f.node.is_some() { "node" } else { "local" },
        "first_failure": failed.unwrap_or(Value::Null),
        "checks": checks,
    })
}

/// The same judgement the proxy probe makes: the helper is a container or a process as the
/// executor runs it, and it must be listening.
async fn check_local_egress_helper(
    runner: Arc<HostEgress>,
    project_root: &str,
    proxy: &Value,
    ipv6_enabled: bool,
) -> Value {
    let JsValue::Object(row) = from_serde(proxy) else {
        return json!({ "ok": false, "reason": "not_running" });
    };
    let check = HelperCheck {
        project_root: project_root.to_owned(),
        ipv6: Arc::new(move || ipv6_enabled),
        runner,
    };
    let out = check.check(&row).await;
    if out.ok {
        json!({ "ok": true })
    } else {
        json!({ "ok": false, "pending": out.pending, "reason": out.reason })
    }
}

/// The Codex kernel fact for [`kernel_check`]: health of the kernel actually serving the slot
/// ([`crate::codex_supervisor::CodexKernelSupervisor::diagnose_kernel`], read-only). `mode` is the
/// serving kernel's mode; `configured_mode` / `shared_account` are set when a shared-mode slot the
/// shared daemon does not know (`404`) is served by a per-slot kernel (#4550).
pub async fn codex_kernel_health(
    sup: &crate::codex_supervisor::CodexKernelSupervisor,
    vm_id: &str,
) -> Value {
    codex_kernel_health_with_runtime_socket(sup, vm_id, None).await
}

/// Like [`codex_kernel_health`], resolving the slot's explicit socket in the same precedence as
/// inference (`vm.kernel_socket` -> `vm.runtime.codex_kernel_socket`) so an aliased shared socket
/// is rejected as a per-slot fallback and custom per-slot sockets are probed directly.
pub async fn codex_kernel_health_for_vm(
    sup: &crate::codex_supervisor::CodexKernelSupervisor,
    vm: &Value,
) -> Value {
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("").trim();
    let runtime_socket = vm
        .get("kernel_socket")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            vm.pointer("/runtime/codex_kernel_socket")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(Path::new);
    codex_kernel_health_with_runtime_socket(sup, vm_id, runtime_socket).await
}

async fn codex_kernel_health_with_runtime_socket(
    sup: &crate::codex_supervisor::CodexKernelSupervisor,
    vm_id: &str,
    runtime_socket: Option<&Path>,
) -> Value {
    let d = sup
        .diagnose_kernel_with_runtime_socket(vm_id, runtime_socket)
        .await;
    let h = d.health;
    let ok = d.healthy
        && crate::codex_supervisor::is_healthy_health_response(&h)
        && (d.serving_mode != crate::codex_supervisor::CodexKernelMode::PerSlot
            || crate::codex_supervisor::is_healthy_per_slot_response(&h, vm_id));
    let err_msg = h.error.clone().or_else(|| {
        crate::codex_supervisor::kernel_error_code(&h).or_else(|| {
            h.json
                .as_ref()
                .and_then(|j| j.get("error").and_then(Value::as_str).map(str::to_owned))
        })
    });
    let mut out = json!({
        "ok": ok,
        "mode": d.serving_mode.as_str(),
        "status": h.status,
        "error": err_msg,
    });
    if d.idle {
        out["idle"] = json!(true);
    }
    if let Some(owner) = d.tracked_owner {
        out["tracked_owner"] = json!(owner.as_str());
    }
    if let Some(missing) = d.shared_account_missing {
        out["configured_mode"] = json!(sup.mode().as_str());
        out["shared_account"] = json!(missing);
    }
    out
}

/// Gather live container, egress, kernel, and watchdog facts from [`SlotPlane`] and [`HostPlane`]
/// and produce the full Node-parity diagnosis document (with `checked_at`).
pub async fn diagnose_slot(
    slots: &SlotPlane,
    host: &HostPlane,
    vm: &Value,
    internal: bool,
) -> Value {
    let now = vm2_jscompat::time::now_millis();
    let js_vm = from_serde(vm);
    let engine = if vm2_slot::kind::is_codex_vm(&js_vm) {
        "codex"
    } else {
        "rust"
    };
    // Only the pool config is read: a bounded read that answers the last copy while the prober or
    // an exit write holds `ctl` across its PostgreSQL save (an unbounded wait here made a diagnose
    // take 5.5-6 s in the 2.0.233 cutover; Node reads its in-memory pool).
    let ipv6 = slots
        .proxies
        .pool_copy(vm2_panel::handlers::proxies::POOL_READ_WAIT)
        .await
        .config
        .get("ipv6_enabled")
        == Some(&JsValue::Bool(true));
    let id = vm
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let host_codex = vm2_slot::kind::uses_host_codex_runtime(&js_vm, &host.env);
    let mut f = Facts {
        engine: engine.to_owned(),
        egress_bin: host
            .egress
            .bin
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        has_credential: vm_has_schedulable_credential(&slots.project_root, vm, now),
        refresh_failed: vm_credential_refresh_failed(vm, now),
        internal,
        host_codex,
        ..Default::default()
    };
    if let Some(w) = slots.kernel_watch.get() {
        f.fault = w.faults.get(&id);
        f.restarts = w
            .watchdog
            .upgrade()
            .map_or(0, |wd| wd.restarts_in_window(&id));
    }
    if host_codex {
        f.kernel_health = codex_kernel_health_for_vm(&host.codex_supervisor, vm).await;
    } else if vm2_hostports::host::node_id(vm).is_some() {
        let vm_obj = match &js_vm {
            JsValue::Object(o) => o.clone(),
            _ => JsObject::new(),
        };
        let d = vm2_slot::lifecycle::SlotRuntime::diagnose(slots.runtime.as_ref(), &vm_obj).await;
        let mut node = NodeFacts::default();
        for (cid, status, code) in d.checks {
            match cid.as_str() {
                "container" => {
                    f.container = if status == "ok" {
                        json!({ "exists": true, "running": true })
                    } else {
                        json!({ "exists": false, "running": false })
                    };
                }
                "kernel" => {}
                _ => {
                    node.checks.push(check(
                        &cid,
                        &cid,
                        &status,
                        code.as_deref(),
                        code.clone().unwrap_or_else(|| status.clone()),
                        None,
                    ));
                }
            }
        }
        f.node = Some(node);
    } else {
        let proxy = vm.get("proxy").cloned().unwrap_or(Value::Null);
        let pj = from_serde(&proxy);
        if vm2_slot::naming::is_local_egress_proxy(Some(&pj)) {
            let pid = proxy
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(vm2_slot::naming::LOCAL_EGRESS_ID)
                .trim()
                .to_owned();
            let net = slots
                .engine
                .inspect_network(&vm2_slot::naming::network_name(&pid))
                .await
                .ok()
                .flatten()
                .map(|n| to_serde(&n));
            let subnet = net.as_ref().and_then(|n| {
                n.pointer("/IPAM/Config/0/Subnet")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
            f.egress = json!({ "ok": subnet.is_some() });
        } else if proxy.is_object() {
            f.egress = check_local_egress_helper(
                slots.egress_runner.clone(),
                &slots.project_root.to_string_lossy(),
                &proxy,
                ipv6,
            )
            .await;
        }
        let name = vm2_slot::slot_exec::slot_exec_container(&js_vm);
        match slots.engine.inspect_container(&name).await {
            Ok(info) => {
                f.container = container_state(info.map(|i| to_serde(&i)).as_ref());
            }
            Err(e) => {
                let msg = if internal {
                    format!("检查失败：{}", redact_secrets(&e.to_string()))
                } else {
                    "检查失败（check_failed）".to_owned()
                };
                f.container = json!({
                    "__check": check("container", "槽位容器", "error", Some("check_failed"), msg, None)
                });
            }
        }
    }
    if !host_codex {
        if engine == "codex" {
            f.kernel_health = codex_kernel_health_for_vm(&host.codex_supervisor, vm).await;
        } else {
            f.kernel_health = host.supervisor.health(vm, 1500).await;
        }
    }
    let mut out = diagnose(vm, &f, ipv6);
    if let Some(c) = f.container.get("__check").cloned() {
        if let Some(arr) = out["checks"].as_array_mut() {
            for x in arr.iter_mut() {
                if x["id"] == "container" {
                    *x = c.clone();
                }
            }
            let first = arr
                .iter()
                .find(|c| c["status"] == "error")
                .map(|c| c["id"].clone());
            out["ok"] = json!(first.is_none());
            out["first_failure"] = first.unwrap_or(Value::Null);
        }
    }
    if let Some(o) = out.as_object_mut() {
        let mut m = Map::new();
        for (k, v) in std::mem::take(o) {
            m.insert(k.clone(), v);
            if k == "vm_id" {
                m.insert("checked_at".into(), json!(vm2_jscompat::time::now_iso()));
            }
        }
        *o = m;
    }
    out
}

#[cfg(test)]
mod tests {

    /// P2-3 (#4649 review): a single quote is a legal cookie octet (RFC 6265 `cookie-octet`);
    /// the mask must not stop at it and leave the rest of the value in the clear.
    #[test]
    fn redact_secrets_masks_a_cookie_value_past_a_single_quote() {
        for text in [
            "Cookie: session=fake-cookie'value-0301; next=fake-cookie-value-0302",
            "cookie=fake-cookie'value-0301",
        ] {
            let shown = redact_secrets(text);
            for secret in ["value-0301", "fake-cookie-value-0302"] {
                assert!(!shown.contains(secret), "{text} -> {shown}");
            }
        }
    }
    use super::*;

    fn find_check<'a>(doc: &'a Value, id: &str) -> &'a Value {
        doc["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()
    }

    /// P2-3 (#4635 review): Cookie values in quoted form are masked pair by pair, including each
    /// value quoted on its own (`name="value"`, RFC 6265 `cookie-value = DQUOTE *cookie-octet
    /// DQUOTE`), where the mask used to stop at the first quote and leak every value.
    #[test]
    fn redact_secrets_masks_every_pair_of_a_quoted_cookie() {
        for text in [
            r#"Cookie: session="fake-cookie-value-0101"; __Secure-next="fake-cookie-value-0102""#,
            r#"set-cookie: session="fake-cookie-value-0101"; __Secure-next="fake-cookie-value-0102""#,
            r#"{\"cookie\":\"session=\\\"fake-cookie-value-0101\\\"; next=\\\"fake-cookie-value-0102\\\"\"}"#,
            r#"Cookie: "session=fake-cookie-value-0101; __Secure-next=fake-cookie-value-0102""#,
            r#"cookie="session=fake-cookie-value-0101; __Secure-next=fake-cookie-value-0102""#,
            r#"{"cookie":"session=fake-cookie-value-0101; __Secure-next=fake-cookie-value-0102"}"#,
            r#"{\"Cookie\":\"session=fake-cookie-value-0101; __Secure-next=fake-cookie-value-0102\"}"#,
            r#"Cookie: 'session=fake-cookie-value-0101; __Secure-next=fake-cookie-value-0102'"#,
        ] {
            let shown = redact_secrets(text);
            for secret in ["fake-cookie-value-0101", "fake-cookie-value-0102"] {
                assert!(!shown.contains(secret), "{text} -> {shown}");
            }
        }
    }

    /// #4550: the five Codex kernel states `kernel_check` must keep apart.
    #[test]
    fn codex_kernel_check_tells_per_slot_fallback_from_a_down_kernel() {
        // 1. Shared account registered and healthy.
        let c = kernel_check(
            "codex",
            true,
            &json!({ "ok": true, "mode": "shared", "status": 200 }),
            false,
        );
        assert_eq!(c["status"], "ok");
        assert_eq!(c["code"], Value::Null);
        assert_eq!(c["detail"]["mode"], "shared");

        // 2. Shared account registered but unhealthy.
        let c = kernel_check(
            "codex",
            true,
            &json!({ "ok": false, "mode": "shared", "status": 200 }),
            false,
        );
        assert_eq!(c["status"], "error");
        assert_eq!(c["code"], "codex_kernel_unhealthy");

        // 3. Shared account 404, a live per-slot kernel serves the slot: warn, real mode shown.
        let c = kernel_check(
            "codex",
            true,
            &json!({
                "ok": true,
                "mode": "per-slot",
                "status": 200,
                "configured_mode": "shared",
                "shared_account": "account_unknown",
            }),
            false,
        );
        assert_eq!(c["status"], "warn");
        assert_eq!(c["code"], "codex_kernel_per_slot_fallback");
        assert_eq!(c["detail"]["mode"], "per-slot");
        assert_eq!(c["detail"]["configured_mode"], "shared");
        assert_eq!(c["detail"]["shared_account"], "account_unknown");
        assert!(c["message"].as_str().unwrap().contains("独立内核"));

        // 4. Shared account 404 and no live per-slot kernel: still a failure.
        let c = kernel_check(
            "codex",
            true,
            &json!({
                "ok": false,
                "mode": "shared",
                "status": 404,
                "configured_mode": "shared",
                "shared_account": "account_unknown",
            }),
            false,
        );
        assert_eq!(c["status"], "error");
        assert_eq!(c["code"], "codex_kernel_unhealthy");

        // 5. Credentialed, untracked slot with shared 404 and no live per-slot listener -> idle warn.
        let c = kernel_check(
            "codex",
            true,
            &json!({
                "ok": false,
                "idle": true,
                "mode": "shared",
                "status": 404,
                "configured_mode": "shared",
                "shared_account": "account_unknown",
            }),
            false,
        );
        assert_eq!(c["status"], "warn");
        assert_eq!(c["code"], "codex_kernel_idle");
        assert_eq!(c["detail"]["mode"], "shared");
        assert_eq!(c["detail"]["shared_account"], "account_unknown");

        // 6. No credential imported: the kernel is not expected to hold the account (skip, never idle).
        let c = kernel_check(
            "codex",
            false,
            &json!({ "ok": false, "idle": true, "mode": "shared", "status": 404 }),
            false,
        );
        assert_eq!(c["status"], "skip");
    }

    #[test]
    fn egress_check_names_the_resolved_helper() {
        let vm = json!({ "id": "vm-example", "proxy": { "id": "px-example", "url": "socks5://203.0.113.7:1080" } });
        for egress in [
            json!({ "ok": true }),
            json!({ "ok": false, "reason": "not_running" }),
        ] {
            let f = Facts {
                egress,
                egress_bin: "kin-proxy".into(),
                ..Default::default()
            };
            let c = egress_check(&vm, &f, false);
            let message = c["message"].as_str().unwrap();
            assert!(message.contains("出口桥 kin-proxy "), "{message}");
        }
    }

    /// Compose runs each exit's helper in its own container and writes no `egress.pid`.
    #[tokio::test]
    async fn helper_container_without_pid_file_is_reported_running() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = std::env::temp_dir().join(format!("diagnose-egress-{}", std::process::id()));
        let root = tmp.to_string_lossy().into_owned();
        let dir = vm2_slot::naming::egress_run_dir(&root, "px-example");
        std::fs::create_dir_all(&dir).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = format!(r#"{{"listen_tcp":"{}"}}"#, listener.local_addr().unwrap());
        std::fs::write(format!("{dir}/egress.json"), listen).unwrap();

        let sock = tmp.join("docker.sock");
        let docker = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = docker.accept().await {
                let mut request = [0; 2048];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                let body = r#"{"State":{"Running":true,"Restarting":false,"Pid":99}}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let env = vm2_core::EnvMap::from_pairs([("VM2API_CONTAINER_NAME", "vm2api")]);
        let engine = Arc::new(vm2_slot::docker_engine::Engine::unix(&sock, ""));
        let runner = Arc::new(HostEgress::default());
        assert!(
            runner
                .exec
                .set(crate::cp_wire::egress::host_executor(&env, &tmp, engine))
                .is_ok()
        );

        let proxy = json!({ "id": "px-example", "url": "socks5://203.0.113.7:1080" });
        let egress = check_local_egress_helper(runner, &root, &proxy, false).await;
        assert_eq!(egress, json!({ "ok": true }));
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// The full document: a per-slot fallback is not the first failure (#4550 repro).
    #[test]
    fn codex_per_slot_fallback_does_not_fail_the_diagnosis() {
        let vm = json!({
            "id": "vm-example",
            "status": "running",
            "platform": "openai",
            "family": "codex",
            "codex_kernel": true,
            "runtime": { "type": "host" },
            "codex": { "has_access": true, "has_refresh": true, "installation_id": "fixture" },
            "proxy": { "id": "px-example", "url": "socks5://203.0.113.7:1080" },
        });
        let mut f = Facts {
            engine: "codex".into(),
            has_credential: true,
            host_codex: true,
            egress: json!({ "ok": true }),
            kernel_health: json!({
                "ok": true,
                "mode": "per-slot",
                "status": 200,
                "configured_mode": "shared",
                "shared_account": "account_unknown",
            }),
            ..Default::default()
        };
        let d = diagnose(&vm, &f, false);
        let k = find_check(&d, "kernel");
        assert_eq!(k["code"], "codex_kernel_per_slot_fallback");
        assert_eq!(d["first_failure"], Value::Null, "{d}");
        assert_eq!(d["ok"], true);

        f.kernel_health = json!({
            "ok": false,
            "mode": "shared",
            "status": 404,
            "error": "account_unknown",
            "configured_mode": "shared",
            "shared_account": "account_unknown",
        });
        let d = diagnose(&vm, &f, false);
        assert_eq!(find_check(&d, "kernel")["code"], "codex_kernel_unhealthy");
        assert_eq!(d["first_failure"], "kernel");
    }

    #[test]
    fn codex_diagnose_credential_and_refresh_error_ignore_claude_stub() {
        let dir = std::env::temp_dir().join(format!(
            "kin-diagnose-codex-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.as_path();
        let now = 1_700_000_000_000.0;

        // 1. Codex slot without Codex credentials, even with vm.claude stub:
        //    must report no_credential (NOT credential_refresh_failed from vm.claude stub).
        let no_cred_vm = json!({
            "id": "vm-cx-diag",
            "status": "running",
            "codex_kernel": true,
            "claude": { "refresh_error": "credential_required", "expires_at": 1_000 },
            "codex": {},
            "proxy": { "id": "px1", "host": "127.0.0.1", "port": 1080 },
        });
        let has_cred = vm_has_schedulable_credential(root, &no_cred_vm, now);
        let refresh_failed = vm_credential_refresh_failed(&no_cred_vm, now);
        assert!(!has_cred);
        assert!(!refresh_failed);
        let doc = diagnose(
            &no_cred_vm,
            &Facts {
                engine: "codex".into(),
                has_credential: has_cred,
                refresh_failed,
                egress: json!({ "ok": true }),
                container: json!({ "exists": true, "running": true }),
                kernel_health: json!({ "ok": true }),
                ..Default::default()
            },
            false,
        );
        assert_eq!(find_check(&doc, "credential")["status"], "error");
        assert_eq!(find_check(&doc, "credential")["code"], "no_credential");

        // 2. Codex slot with vm.codex.refresh_error = oauth_revoked and no tokens -> credential_refresh_failed
        let revoked_vm = json!({
            "id": "vm-cx-diag",
            "status": "running",
            "codex_kernel": true,
            "codex": { "refresh_error": "oauth_revoked", "has_access": false },
            "proxy": { "id": "px1", "host": "127.0.0.1", "port": 1080 },
        });
        let has_cred = vm_has_schedulable_credential(root, &revoked_vm, now);
        let refresh_failed = vm_credential_refresh_failed(&revoked_vm, now);
        assert!(!has_cred);
        assert!(refresh_failed);
        let doc = diagnose(
            &revoked_vm,
            &Facts {
                engine: "codex".into(),
                has_credential: has_cred,
                refresh_failed,
                egress: json!({ "ok": true }),
                container: json!({ "exists": true, "running": true }),
                kernel_health: json!({ "ok": true }),
                ..Default::default()
            },
            false,
        );
        assert_eq!(
            find_check(&doc, "credential")["code"],
            "credential_refresh_failed"
        );

        // 3. Codex slot with codex-credentials.json -> credential check is ok
        crate::cp_routes::vm_codex::write_codex_accounts(
            root,
            "vm-cx-diag",
            &[json!({ "id": "a1", "access_token": "tok-live" })],
        )
        .unwrap();
        let has_cred = vm_has_schedulable_credential(root, &no_cred_vm, now);
        assert!(has_cred);
        let doc = diagnose(
            &no_cred_vm,
            &Facts {
                engine: "codex".into(),
                has_credential: has_cred,
                refresh_failed: false,
                egress: json!({ "ok": true }),
                container: json!({ "exists": true, "running": true }),
                kernel_health: json!({ "ok": true }),
                ..Default::default()
            },
            false,
        );
        assert_eq!(find_check(&doc, "credential")["status"], "ok");
        assert_eq!(doc["ok"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_diagnose_rejects_stale_credentials_after_refresh_failure() {
        let root = std::env::temp_dir().join(format!(
            "kin-diagnose-stale-codex-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        crate::cp_routes::vm_codex::write_codex_accounts(
            &root,
            "vm-stale-codex",
            &[json!({ "access_token": "old-access", "refresh_token": "old-refresh" })],
        )
        .unwrap();
        let now = 1_700_000_000_000.0;
        let mut checks = Vec::new();
        for (code, expires_at, expected) in [
            ("oauth_revoked", 1_700_003_600_000_i64, "error"),
            ("refresh_rejected", 1_699_999_999_000, "error"),
            ("refresh_rejected", 1_700_003_600_000, "ok"),
        ] {
            let revoked = code == "oauth_revoked";
            let vm = json!({
                "id": "vm-stale-codex",
                "status": if revoked { "paused" } else { "running" },
                "schedulable": !revoked,
                "unschedulable": revoked.then(|| json!({ "reason": "oauth_revoked" })),
                "codex_kernel": true,
                "refresh_error": code,
                "codex": {
                    "has_access": true,
                    "has_refresh": true,
                    "expires_at": expires_at,
                    "refresh_error": code
                }
            });
            let doc = diagnose(
                &vm,
                &Facts {
                    engine: "codex".into(),
                    has_credential: vm_has_schedulable_credential(&root, &vm, now),
                    refresh_failed: vm_credential_refresh_failed(&vm, now),
                    ..Default::default()
                },
                false,
            );
            checks.push((code, expected, find_check(&doc, "credential").clone()));
        }
        std::fs::remove_dir_all(&root).unwrap();
        for (code, expected, check) in checks {
            assert_eq!(check["status"], expected, "{code}");
            if expected == "error" {
                assert_eq!(check["code"], "credential_refresh_failed", "{code}");
            }
        }
    }
}
